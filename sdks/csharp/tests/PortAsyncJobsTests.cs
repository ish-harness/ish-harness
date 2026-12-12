using System.Text.Json;
using static Ish.Harness.Tests.PortSupport;

namespace Ish.Harness.Tests;

/// <summary>Ports of the async job store assertions (OpsCoverageChecks.cs:143) and of AsyncDelegationFleet
/// (Program.cs:862) onto the typed async job handle. See sdks/generator/TEST_PORT_LEDGER.md.</summary>
public static class PortAsyncJobsTests
{
    /// <summary>The job of a job response (the old AsyncJobStore wrapper returned that member).</summary>
    private static JsonElement Job(object? response)
    {
        var element = El(response);
        return element.TryGetProperty("job", out var job) ? job : element;
    }

    private static string Id(JsonElement job) => job.GetProperty("job_id").GetString()!;

    private static (string Id, string Token) Claimed(AsyncJobsHandle jobs, string worker, string prompt)
    {
        jobs.Launch(new AsyncJobsLaunchRequest { SubagentName = "worker", Prompt = prompt });
        var claimed = El(jobs.Claim(new AsyncJobsClaimRequest { WorkerId = worker, LeaseSeconds = 30 }).Job);
        return (Id(claimed), claimed.GetProperty("claim").GetProperty("token").GetString()!);
    }

    // OpsCoverageChecks.cs:143
    [Test]
    public static void PortOpsAsyncJobLifecycleClaimsLeasesAndRestartRecovery()
    {
        using var client = new IshClient();
        using var dir = Check.Temp();
        using var jobs = client.AsyncJobsCreateHandle(new AsyncJobsCreateRequest { DbPath = Path.Combine(dir.Path, "jobs.db") });
        var first = Job(jobs.Launch(new AsyncJobsLaunchRequest { SubagentName = "worker", Prompt = "first prompt" }));
        var firstId = Id(first);
        Check.Equal("running", first.GetProperty("status").GetString(), "launched status");
        Check.Equal("first prompt", Job(jobs.Get(new AsyncJobsGetRequest { JobId = firstId })).GetProperty("prompt").GetString(), "launched job");
        Check.That(jobs.Get(new AsyncJobsGetRequest { JobId = "job_missing" }).Job is null, "Rust returned a job for an unknown id");
        Check.That(El(jobs.List()).GetProperty("jobs").EnumerateArray().Any(job => Id(job) == firstId), "Rust did not list the job");
        Check.That(Job(jobs.Update(new AsyncJobsUpdateRequest { JobId = firstId, Message = "extra" })).GetProperty("prompt").GetString()!.Contains("extra"), "Rust did not apply the job update");
        var completed = Job(jobs.Complete(new AsyncJobsCompleteRequest { JobId = firstId, Result = "done" }));
        Check.That(completed.GetProperty("status").GetString() == "completed" && completed.GetProperty("result").GetString() == "done", "Rust did not complete the job");
        var second = Id(Job(jobs.Launch(new AsyncJobsLaunchRequest { SubagentName = "worker", Prompt = "p2" })));
        var failed = Job(jobs.Fail(new AsyncJobsFailRequest { JobId = second, Error = "boom" }));
        Check.That(failed.GetProperty("status").GetString() == "failed" && failed.GetProperty("error").GetString() == "boom", "Rust did not fail the job");
        var third = Id(Job(jobs.Launch(new AsyncJobsLaunchRequest { SubagentName = "worker", Prompt = "p3" })));
        Check.Equal("cancelled", Job(jobs.Cancel(new AsyncJobsCancelRequest { JobId = third })).GetProperty("status").GetString(), "cancelled status");

        // Claimed lifecycle: each terminal transition needs the lease token Rust issued.
        var (id, token) = Claimed(jobs, "w1", "claimed-complete");
        Check.Equal(token, Job(jobs.Renew(new AsyncJobsRenewRequest { JobId = id, WorkerId = "w1", ClaimToken = token, LeaseSeconds = 30 })).GetProperty("claim").GetProperty("token").GetString(), "renewed lease token");
        ExpectIshError(() => jobs.CompleteClaimed(new AsyncJobsCompleteClaimedRequest { JobId = id, WorkerId = "w1", ClaimToken = "bad-token", Result = "x" }), "lease", "claimed completion with a wrong token");
        Check.Equal("claimed-result", Job(jobs.CompleteClaimed(new AsyncJobsCompleteClaimedRequest { JobId = id, WorkerId = "w1", ClaimToken = token, Result = "claimed-result" })).GetProperty("result").GetString(), "claimed result");

        var (failId, failToken) = Claimed(jobs, "w1", "claimed-fail");
        Check.Equal("failed", Job(jobs.FailClaimed(new AsyncJobsFailClaimedRequest { JobId = failId, WorkerId = "w1", ClaimToken = failToken, Error = "bad" })).GetProperty("status").GetString(), "claimed failure");
        var (cancelId, cancelToken) = Claimed(jobs, "w1", "claimed-cancel");
        Check.Equal("cancelled", Job(jobs.CancelClaimed(new AsyncJobsCancelClaimedRequest { JobId = cancelId, WorkerId = "w1", ClaimToken = cancelToken })).GetProperty("status").GetString(), "claimed cancel");
        var (updateId, updateToken) = Claimed(jobs, "w1", "claimed-update");
        Check.That(Job(jobs.UpdateClaimed(new AsyncJobsUpdateClaimedRequest { JobId = updateId, WorkerId = "w1", ClaimToken = updateToken, Message = "hint" })).GetProperty("prompt").GetString()!.Contains("hint"), "Rust did not update the claimed job");
        var (releaseId, releaseToken) = Claimed(jobs, "w2", "claimed-release");
        jobs.Release(new AsyncJobsReleaseRequest { JobId = releaseId, WorkerId = "w2", ClaimToken = releaseToken });
        var released = Job(jobs.Get(new AsyncJobsGetRequest { JobId = releaseId }));
        Check.That(!released.TryGetProperty("claim", out var leftover) || leftover.ValueKind == JsonValueKind.Null, "Rust kept the lease after release");

        // A job left running by a closed store is interrupted when the database is reopened.
        var restartPath = Path.Combine(dir.Path, "restart.db");
        string interruptedId;
        using (var before = client.AsyncJobsCreateHandle(new AsyncJobsCreateRequest { DbPath = restartPath }))
            interruptedId = Id(Job(before.Launch(new AsyncJobsLaunchRequest { SubagentName = "worker", Prompt = "survives restart" })));
        using var after = client.AsyncJobsCreateHandle(new AsyncJobsCreateRequest { DbPath = restartPath });
        Check.Equal("interrupted", Job(after.Get(new AsyncJobsGetRequest { JobId = interruptedId })).GetProperty("status").GetString(), "orphaned job status");
        var reconciled = Job(after.Reconcile(new AsyncJobsReconcileRequest { JobId = interruptedId, Outcome = AsyncJobsReconcileRequestOutcome.Completed, Detail = "verified externally" }));
        Check.That(reconciled.GetProperty("status").GetString() == "completed" && reconciled.GetProperty("result").GetString() == "verified externally", "Rust did not reconcile the interrupted job");
        ExpectIshError(() => after.Reconcile(new AsyncJobsReconcileRequest { JobId = interruptedId, Outcome = AsyncJobsReconcileRequestOutcome.Completed, Detail = "again" }), "not interrupted", "second reconcile");
    }

    // Program.cs:862
    [Test]
    public static void PortAsyncDelegationToolsAndLaunchActionComeFromRust()
    {
        using var client = new IshClient();
        // The old fleet registered the host callback name with Rust, then served the six tool descriptors Rust returns.
        client.AsyncJobFormat(new AsyncJobFormatRequest { Action = "validate_name", SubagentName = "fleet_worker" });
        var tools = client.AsyncJobToolDefinitions().Tools;
        Check.That(tools.Count == 6 && tools.All(tool => tool.ContainsKey("parameters") && tool["parameters"] is not null), "Rust did not return six tool descriptors with parameters");
        Check.That(tools.Any(tool => tool["name"]?.ToString() == "launch_subagent"), "the launch_subagent descriptor is missing");

        using var jobs = client.AsyncJobsCreateHandle();
        var action = jobs.ToolAction(new AsyncJobsToolActionRequest
        {
            ToolName = AsyncJobsToolActionRequestToolName.LaunchSubagent, Subagents = ["fleet_worker"],
            Arguments = new Dictionary<string, object?> { ["subagent_name"] = "fleet_worker", ["prompt"] = "inspect the workspace" },
        });
        Check.Equal(AsyncJobsToolActionResponseAction.Launch, action.Action, "tool action");
        Check.That(action.Text.Contains("launched in background"), $"Rust did not return its launch response: {action.Text}");
        // The host callback prompt is what the old fleet scheduled: Rust names the job and its prompt.
        Check.Equal("inspect the workspace", El(action.Job).GetProperty("prompt").GetString(), "prompt Rust names for the host callback");
        Check.Equal("fleet_worker", El(action.Job).GetProperty("subagent_name").GetString(), "subagent Rust names for the host callback");
    }
}
