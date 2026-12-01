using System.Text.Json;

namespace Ish.Harness;

/// <summary>Runs evaluation cases through a host agent callback and delegates scoring to Rust.</summary>
public sealed class AgentEvaluator
{
    private readonly EvaluationClient _evaluation;
    private readonly Func<string, CancellationToken, Task<JsonElement>> _runAgent;

    public AgentEvaluator(EvaluationClient evaluation, Func<string, CancellationToken, Task<JsonElement>> runAgent)
    {
        _evaluation = evaluation ?? throw new ArgumentNullException(nameof(evaluation));
        _runAgent = runAgent ?? throw new ArgumentNullException(nameof(runAgent));
    }

    public async Task<JsonElement> RunCasesAsync(IReadOnlyList<EvalCase> cases, int concurrency = 4,
        bool captureArtifact = false, bool captureInputs = true, string? persistenceHandle = null,
        string? runId = null, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(cases);
        var prepared = _evaluation.PrepareScheduledRun(cases, concurrency, captureArtifact, captureInputs, persistenceHandle, runId);
        var runHandle = prepared.GetProperty("run_handle").GetString()!;

        try
        {
            var assignments = prepared.GetProperty("assignments").EnumerateArray().Select(item => item.Clone()).ToArray();
            var tasks = assignments.Select(assignment => RunAssignmentLoopAsync(assignment, runHandle, cancellationToken)).ToArray();
            await Task.WhenAll(tasks).ConfigureAwait(false);
        }
        catch (OperationCanceledException error)
        {
            try { _evaluation.FinishRun("cancelled", runHandle: runHandle); }
            catch (Exception terminalizationError) { error.Data["IshEvaluationTerminalizationError"] = terminalizationError; }
            throw;
        }
        catch (Exception error)
        {
            try { _evaluation.FinishRun("failed", runHandle: runHandle); }
            catch (Exception terminalizationError) { error.Data["IshEvaluationTerminalizationError"] = terminalizationError; }
            throw;
        }

        try
        {
            var finished = _evaluation.FinishRun("completed", runHandle: runHandle);
            return finished.GetProperty("result").Clone();
        }
        catch (Exception error)
        {
            try { _evaluation.FinishRun("failed", runHandle: runHandle); }
            catch (Exception terminalizationError) { error.Data["IshEvaluationTerminalizationError"] = terminalizationError; }
            throw;
        }
    }

    public Task<JsonElement> ReexecuteArtifactAsync(JsonElement artifact, int concurrency = 4,
        string? persistenceHandle = null, string? runId = null, CancellationToken cancellationToken = default)
    {
        var replay = _evaluation.ReplayArtifactForExecution(artifact);
        if (!replay.GetProperty("replayable").GetBoolean())
            throw new ArgumentException("re-execution requires an artifact created with input capture", nameof(artifact));
        var cases = JsonSerializer.Deserialize<EvalCase[]>(replay.GetProperty("cases").GetRawText(), IshClient.JsonDefaults.Options)
            ?? throw new IshException("Rust returned no replay cases.");
        return RunCasesAsync(cases, concurrency, captureArtifact: true, captureInputs: true,
            persistenceHandle, runId, cancellationToken);
    }

    public async Task<JsonElement> RunJsonlAsync(string path, int concurrency = 4,
        CancellationToken cancellationToken = default)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(path);
        var contents = await File.ReadAllTextAsync(path, cancellationToken).ConfigureAwait(false);
        var cases = _evaluation.ParseJsonl(contents);
        return await RunCasesAsync(cases, concurrency, cancellationToken: cancellationToken).ConfigureAwait(false);
    }

    public string FormatScoreboard(JsonElement suite)
    {
        return _evaluation.FormatScoreboard(suite);
    }

    public async Task<JsonElement> RunCaseAsync(EvalCase item, CancellationToken cancellationToken = default) =>
        (await RunCaseCaptureAsync(item, cancellationToken).ConfigureAwait(false)).Result;

    private async Task<(JsonElement Result, JsonElement Capture)> RunCaseCaptureAsync(EvalCase item, CancellationToken cancellationToken)
    {
        var timerHandle = _evaluation.StartRunCaseTimer();
        JsonElement agentResult;
        try
        {
            agentResult = await _runAgent(item.Input, cancellationToken).ConfigureAwait(false);
        }
        catch (OperationCanceledException error) when (cancellationToken.IsCancellationRequested)
        {
            _evaluation.RecordRunCase(item, null, error.Message, timerHandle);
            throw;
        }
        catch (Exception error)
        {
            if (cancellationToken.IsCancellationRequested)
            {
                _evaluation.RecordRunCancelled(item, timerHandle);
                cancellationToken.ThrowIfCancellationRequested();
            }
            var failed = _evaluation.RecordRunCase(item, null, error.Message, timerHandle);
            return (failed.GetProperty("result").Clone(), failed.GetProperty("capture").Clone());
        }
        if (cancellationToken.IsCancellationRequested)
        {
            _evaluation.RecordRunCancelled(item, timerHandle);
            cancellationToken.ThrowIfCancellationRequested();
        }
        var evaluated = _evaluation.RecordRunCase(item, agentResult, null, timerHandle);
        return (evaluated.GetProperty("result").Clone(), evaluated.GetProperty("capture").Clone());
    }

    private async Task RunAssignmentLoopAsync(JsonElement initial, string runHandle, CancellationToken cancellationToken)
    {
        JsonElement? assignment = initial;
        while (assignment is not null)
        {
            var current = assignment.Value;
            var item = JsonSerializer.Deserialize<EvalCase>(current.GetProperty("case").GetRawText(), IshClient.JsonDefaults.Options)
                ?? throw new IshException("Rust returned an invalid evaluation assignment.");
            var timerHandle = _evaluation.StartRunCaseTimer();
            JsonElement? agentResult = null;
            string? error = null;
            try
            {
                agentResult = await _runAgent(item.Input, cancellationToken).ConfigureAwait(false);
            }
            catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
            {
                _evaluation.RecordRunCancelled(item, timerHandle, runHandle,
                    current.GetProperty("assignment_id").GetString());
                throw;
            }
            catch (Exception callbackError)
            {
                if (cancellationToken.IsCancellationRequested)
                {
                    _evaluation.RecordRunCancelled(item, timerHandle, runHandle,
                        current.GetProperty("assignment_id").GetString());
                    throw new OperationCanceledException(callbackError.Message, callbackError, cancellationToken);
                }
                error = callbackError.Message;
            }
            var recorded = _evaluation.RecordRunCase(item, agentResult, error, timerHandle, runHandle,
                current.GetProperty("assignment_id").GetString());
            assignment = recorded.TryGetProperty("next_assignment", out var next) && next.ValueKind == JsonValueKind.Object
                ? next.Clone() : null;
        }
    }

}
