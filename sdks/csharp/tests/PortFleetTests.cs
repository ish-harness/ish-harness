using System.Collections.Concurrent;
using System.Text.Json;
using static Ish.Harness.Tests.PortSupport;

namespace Ish.Harness.Tests;

/// <summary>Ports of AsyncDelegationFleet (sdks/csharp/tests/Program.cs:862) onto the generated fleet (ish/Fleet.g.cs), plus the
/// behaviours Rust owns and the host must reflect: launch to completion, cancel (the handler's token), drain, list/get and
/// close. See sdks/generator/TEST_PORT_LEDGER.md.</summary>
public static class PortFleetTests
{
    private static IReadOnlyDictionary<string, Func<CancellationToken, string, ValueTask<string>>> Subagents(params (string Name, Func<CancellationToken, string, ValueTask<string>> Handler)[] items) =>
        items.ToDictionary(item => item.Name, item => item.Handler);

    private static void WaitFor(Func<bool> condition, string what)
    {
        var deadline = DateTime.UtcNow.AddSeconds(10);
        while (!condition())
        {
            if (DateTime.UtcNow > deadline) throw new CheckFailed($"timed out waiting for {what}");
            Thread.Sleep(10);
        }
    }

    private static string JobStatus(AsyncDelegationFleet fleet, string jobId) => fleet.Get(jobId)?.Status ?? "(unknown job)";

    // Program.cs:862
    [Test]
    public static async Task PortAsyncDelegationFleetUsesRustToolsAndSchedulesHostCallback()
    {
        using var client = new IshClient();
        var prompt = new TaskCompletionSource<string>(TaskCreationOptions.RunContinuationsAsynchronously);
        using var fleet = new AsyncDelegationFleet(client, Subagents(("fleet_worker", (_, text) =>
        {
            prompt.TrySetResult(text);
            return ValueTask.FromResult("fleet callback result");
        })));
        var tools = fleet.GetTools();
        Check.Equal(6, tools.Count, "Rust's six fleet tool descriptors");
        // Rust's descriptors pass through untouched: agent.run runs each operation inside Rust, the host adds no executor.
        Check.That(tools.All(tool => tool.Parameters.HasValue && tool.Execute is null && tool.Operation == "async_fleet.tool_action" && tool.ResultTextField is not null),
            "every tool is Rust's descriptor with its operation and no host executor");
        Check.That(tools.All(tool => tool.BasePayload.HasValue), "every tool carries Rust's base payload");
        fleet.Launch("fleet_worker", "inspect the workspace");
        Check.Equal("inspect the workspace", await prompt.Task.WaitAsync(TimeSpan.FromSeconds(5)), "prompt the handler received");
    }

    [Test]
    public static void PortFleetRegisterSubagentAddsANameToTheRunningRustFleet()
    {
        using var client = new IshClient();
        using var fleet = new AsyncDelegationFleet(client, Subagents(("echo", (_, text) => ValueTask.FromResult(text))));
        var added = client.AsyncFleetRegisterSubagent(new AsyncFleetRegisterSubagentRequest { Handle = fleet.Handle, Name = "late" });
        Check.That(added.Registered, "first registration");
        Check.Equal("echo,late", string.Join(",", added.Subagents), "served names");
        Check.That(!client.AsyncFleetRegisterSubagent(new AsyncFleetRegisterSubagentRequest { Handle = fleet.Handle, Name = "late" }).Registered, "idempotent");
        var refused = false;
        try { client.AsyncFleetRegisterSubagent(new AsyncFleetRegisterSubagentRequest { Handle = fleet.Handle, Name = " " }); }
        catch (IshException) { refused = true; }
        Check.That(refused, "Rust refuses a blank name");
    }

    [Test]
    public static void PortFleetLaunchRunsTheHandlerAndRustRecordsTheResult()
    {
        using var client = new IshClient();
        using var fleet = new AsyncDelegationFleet(client, Subagents(("echo", (_, text) => ValueTask.FromResult("echo:" + text))));
        Check.That(fleet.Handle.Length > 0 && fleet.StoreHandle.Length > 0, "the fleet and its job store have Rust handles");
        var launched = fleet.Launch("echo", "ping");
        Check.Equal("echo", launched.Job.SubagentName, "launched subagent");
        Check.Equal("ping", launched.Job.Prompt, "launched prompt");
        var drained = fleet.Drain(10);
        Check.That(drained.Idle && drained.Running == 0, "the fleet is idle after the job finished");
        var job = fleet.Get(launched.Job.JobId) ?? throw new CheckFailed("job is unknown after launch");
        Check.Equal("completed", job.Status, "job status");
        Check.Equal("echo:ping", job.Result, "job result is the handler's output");
        Check.That(job.CompletedAt.HasValue, "a finished job has a completion time");
    }

    [Test]
    public static void PortFleetHandlerFailureFailsTheJobWithItsMessage()
    {
        using var client = new IshClient();
        using var fleet = new AsyncDelegationFleet(client, Subagents(("boom", (_, _) => throw new InvalidOperationException("subagent exploded"))));
        var job = fleet.Launch("boom", "x").Job;
        Check.That(fleet.Drain(10).Idle, "fleet idle");
        var done = fleet.Get(job.JobId)!;
        Check.Equal("failed", done.Status, "job status");
        Check.That(done.Error?.Contains("subagent exploded", StringComparison.Ordinal) == true, $"job error: {done.Error}");
    }

    [Test]
    public static void PortFleetCancelCancelsTheHandlersTokenAndTheJob()
    {
        using var client = new IshClient();
        var started = new ManualResetEventSlim();
        var tokenCancelled = new ManualResetEventSlim();
        using var fleet = new AsyncDelegationFleet(client, Subagents(("slow", async (token, _) =>
        {
            started.Set();
            try { await Task.Delay(Timeout.Infinite, token); }
            catch (OperationCanceledException) { tokenCancelled.Set(); throw; }
            return "never";
        })));
        var job = fleet.Launch("slow", "wait").Job;
        Check.That(started.Wait(TimeSpan.FromSeconds(10)), "the handler started");
        Check.Equal("running", JobStatus(fleet, job.JobId), "job status while the handler runs");
        Check.That(!fleet.Drain(0.05).Idle, "drain times out while a job runs");
        fleet.Cancel(job.JobId);
        Check.That(tokenCancelled.Wait(TimeSpan.FromSeconds(10)), "Rust's cancel request cancelled the handler's token");
        Check.That(fleet.Drain(10).Idle, "fleet idle after the cancel");
        Check.Equal("cancelled", JobStatus(fleet, job.JobId), "a job whose handler stopped after a cancel is cancelled, not failed");
    }

    [Test]
    public static void PortFleetCancelToolCancelsARunningJobThroughTheAgentTool()
    {
        using var client = new IshClient();
        var started = new ManualResetEventSlim();
        var tokenCancelled = new ManualResetEventSlim();
        using var fleet = new AsyncDelegationFleet(client, Subagents(("slow", async (token, _) =>
        {
            started.Set();
            try { await Task.Delay(Timeout.Infinite, token); }
            catch (OperationCanceledException) { tokenCancelled.Set(); throw; }
            return "never";
        })));
        // agent.run executes each fleet descriptor's operation (async_fleet.tool_action) in Rust with its base payload plus the model's
        // arguments; this is that call.
        var tools = fleet.GetTools().ToDictionary(tool => tool.Name);
        string Call(string tool, string arguments) => client.AsyncFleetToolAction(new AsyncFleetToolActionRequest
        {
            Handle = fleet.Handle, ToolName = tool, Arguments = JsonSerializer.Deserialize<Dictionary<string, object?>>(arguments, IshJson.Options),
        }).Text;
        var launched = Call("launch_subagent", """{"subagent_name":"slow","prompt":"wait"}""");
        Check.That(started.Wait(TimeSpan.FromSeconds(10)), "the handler started");
        var jobId = fleet.List().Single().JobId;
        Check.That(launched.Contains(jobId, StringComparison.Ordinal), $"Rust's launch text names the job: {launched}");
        var cancelName = tools.Keys.Single(name => name.Contains("cancel", StringComparison.Ordinal));
        Call(cancelName, $$"""{"job_id":"{{jobId}}"}""");
        Check.That(tokenCancelled.Wait(TimeSpan.FromSeconds(10)), "the cancel tool cancelled the handler's token");
        fleet.Drain(10);
        Check.Equal("cancelled", JobStatus(fleet, jobId), "job status");
    }

    [Test]
    public static void PortFleetDrainReportsIdleOnlyOnceEveryJobFinished()
    {
        using var client = new IshClient();
        var release = new TaskCompletionSource();
        using var fleet = new AsyncDelegationFleet(client, Subagents(("held", async (_, _) =>
        {
            await release.Task;
            return "released";
        })));
        var first = fleet.Launch("held", "a").Job.JobId;
        var second = fleet.Launch("held", "b").Job.JobId;
        var busy = fleet.Drain(0.05);
        Check.That(!busy.Idle && busy.Running == 2, $"two jobs running: idle={busy.Idle} running={busy.Running}");
        release.SetResult();
        var idle = fleet.Drain(10);
        Check.That(idle.Idle && idle.Running == 0, "idle once both finished");
        Check.Equal("completed", JobStatus(fleet, first), "first job");
        Check.Equal("completed", JobStatus(fleet, second), "second job");
    }

    [Test]
    public static void PortFleetListAndGetReturnRustJobRecords()
    {
        using var client = new IshClient();
        using var fleet = new AsyncDelegationFleet(client, Subagents(("one", (_, text) => ValueTask.FromResult("1:" + text)), ("two", (_, text) => ValueTask.FromResult("2:" + text))));
        Check.Equal(0, fleet.List().Count, "no jobs before a launch");
        var a = fleet.Launch("one", "x").Job.JobId;
        var b = fleet.Launch("two", "y").Job.JobId;
        fleet.Drain(10);
        var jobs = fleet.List().ToDictionary(job => job.JobId);
        Check.Equal(2, jobs.Count, "two job records");
        Check.Equal("1:x", jobs[a].Result, "first result");
        Check.Equal("2:y", jobs[b].Result, "second result");
        Check.Equal("two", jobs[b].SubagentName, "second subagent");
        Check.That(fleet.Get("no-such-job") is null, "an unknown job id is null");
    }

    [Test]
    public static void PortFleetLaunchOfAnUnregisteredSubagentIsRustsAnswerAndRunsNoHandler()
    {
        using var client = new IshClient();
        var ran = false;
        using var fleet = new AsyncDelegationFleet(client, Subagents(("known", (_, _) => { ran = true; return ValueTask.FromResult(""); })));
        var failure = Check.Throws<IshException>(() => fleet.Launch("stranger", "x"), "launching an unregistered subagent");
        Check.That(failure.Message.Length > 0, "Rust explains the refusal");
        Check.That(!ran, "no handler ran");
        Check.Equal(0, fleet.List().Count, "no job was recorded");
    }

    [Test]
    public static void PortFleetCloseCancelsRunningJobsWaitsForHandlersAndIsIdempotent()
    {
        using var client = new IshClient();
        var started = new ManualResetEventSlim();
        var finished = new ManualResetEventSlim();
        var fleet = new AsyncDelegationFleet(client, Subagents(("slow", async (token, _) =>
        {
            started.Set();
            try { await Task.Delay(Timeout.Infinite, token); }
            finally { finished.Set(); }
            return "never";
        })));
        fleet.Launch("slow", "wait");
        Check.That(started.Wait(TimeSpan.FromSeconds(10)), "the handler started");
        fleet.Close();
        Check.That(finished.IsSet, "Close returned only after the handler stopped (Rust joins its job threads)");
        fleet.Close();
        fleet.Dispose();
        ExpectIshError(() => fleet.List(), "", "operations on a closed fleet are refused by Rust");
    }

    [Test]
    public static void PortFleetJobStoreIsDurableWhenADatabasePathIsGiven()
    {
        using var temp = Check.Temp();
        var path = System.IO.Path.Combine(temp.Path, "jobs.db");
        using var client = new IshClient();
        string jobId;
        using (var fleet = new AsyncDelegationFleet(client, Subagents(("echo", (_, text) => ValueTask.FromResult("echo:" + text))), path))
        {
            jobId = fleet.Launch("echo", "kept").Job.JobId;
            fleet.Drain(10);
        }
        Check.That(File.Exists(path), "Rust created the SQLite job store");
        using var reopened = new AsyncDelegationFleet(client, Subagents(("echo", (_, text) => ValueTask.FromResult(text))), path);
        Check.Equal("echo:kept", reopened.Get(jobId)?.Result, "the finished job survived the restart");
    }

    [Test]
    public static void PortFleetHandlersRunConcurrentlyOnRustThreads()
    {
        using var client = new IshClient();
        var inside = new ConcurrentDictionary<int, bool>();
        var barrier = new Barrier(3);
        using var fleet = new AsyncDelegationFleet(client, Subagents(("meet", (_, _) =>
        {
            inside[Environment.CurrentManagedThreadId] = true;
            Check.That(barrier.SignalAndWait(TimeSpan.FromSeconds(10)), "three handlers were running at the same time");
            return ValueTask.FromResult("met");
        })));
        for (var i = 0; i < 3; i++) fleet.Launch("meet", "p" + i);
        Check.That(fleet.Drain(20).Idle, "all three finished");
        Check.That(fleet.List().All(job => job.Status == "completed"), "all jobs completed (the barrier needed concurrency)");
    }

    [Test]
    public static void PortFleetServesSynchronousSubagentHandlers()
    {
        using var client = new IshClient();
        using var fleet = new AsyncDelegationFleet(client, new Dictionary<string, Func<CancellationToken, string, string>> { ["echo"] = (_, text) => "sync:" + text });
        fleet.RegisterSubagent("late", (_, text) => "late:" + text);
        var first = fleet.Launch("echo", "ping").Job.JobId;
        var second = fleet.Launch("late", "pong").Job.JobId;
        Check.That(fleet.Drain(10).Idle, "the fleet is idle after the jobs finished");
        Check.Equal("sync:ping", fleet.Get(first)?.Result, "the synchronous handler's output");
        Check.Equal("late:pong", fleet.Get(second)?.Result, "the synchronous registered handler's output");
    }
}
