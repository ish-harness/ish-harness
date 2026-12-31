// The case kinds of 0.2.1: usage across nested runs, attempts on stream chunks, refused chunks. Each runs its scenario through the SDK's public classes.
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal static class UsageProbes
{
    private static string PromptOf(JsonNode? testCase) => Js.Str(Js.At(testCase, "user_prompt")) ?? "Return the expected response.";

    private static string MockUrl() => Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL") ?? throw new InvalidOperationException("ISH_CONFORMANCE_MOCK_URL is not set");

    /// <summary>GET `{mock}/__signal/<name>` and wait for the answer: tells the mock that this point was reached.</summary>
    public static void MockSignal(string name)
    {
        using var client = new HttpClient { Timeout = TimeSpan.FromSeconds(10) };
        client.GetByteArrayAsync($"{MockUrl()}/__signal/{name}").GetAwaiter().GetResult();
    }

    /// <summary>An explicit Close() of a handle a live core object names (a Context the session's agent names) closes it at once, while the session is
    /// still open: a raw operation on it fails right after.</summary>
    public static JsonNode PinnedClose(JsonNode? testCase)
    {
        var directory = Directory.CreateTempSubdirectory("ish-pinned-close-").FullName;
        var modelConfig = Js.Obj(("provider", "openai_chat"), ("name", "gpt-4.1"), ("base_url", MockUrl()), ("api_key", "conformance-test-key"));
        var store = new Persistence(path: Path.Combine(directory, "sessions.db"));
        var context = new Context();
        var session = new Agent(name: "conformance-session", modelConfig: modelConfig, persistence: store, context: context).StartSession();
        JsonObject after;
        try
        {
            var handle = context.Handle();
            context.Close();
            try
            {
                Host.Call("context.list", Js.Obj(("handle", handle)));
                after = Js.Obj(("code", null), ("error", null));
            }
            catch (IshException error)
            {
                after = Js.Obj(("code", error.Code), ("error", error.Message));
            }
        }
        finally
        {
            session.Close();
            store.Close();
        }
        return Js.Obj(("context_after_close", after));
    }

    /// <summary>A host model answer that reports its own prompt tokens (no completion tokens, so total equals prompt).</summary>
    private static ModelResponse UsageReply(string? content, long promptTokens, ToolCall? toolCall = null) =>
        toolCall is null
            ? new ModelResponse { Content = content, PromptTokens = promptTokens, CompletionTokens = 0 }
            : new ModelResponse { ToolCalls = [toolCall], PromptTokens = promptTokens, CompletionTokens = 0 };

    private static void SetUsageError(JsonObject child, IshException error)
    {
        child["ok"] = false;
        child["code"] = error.Code;
        child["total_tokens"] = error.RawDetails.TryGetValue("total_tokens", out var total) ? Js.FromEl(total) : null;
    }

    /// <summary>The parent delegates once to the host subagent `reviewer` (10 prompt tokens), then answers (10); the subagent's function runs the
    /// child as its own Agent with the forwarded `delegation` (7). What the child and the parent report.</summary>
    private static JsonObject UsageParentRun(long? maxTotalTokens = null, BudgetExitPolicy? onBudgetExceeded = null)
    {
        var child = new JsonObject();
        ModelResponse ChildModel(HostModelRequest request, ModelChunks chunks) => UsageReply("child done", 7);

        object Reviewer(JsonObject args, Cancellation cancellation)
        {
            var agent = new Agent(name: "reviewer", modelHandler: ChildModel, delegation: Js.Clone(Js.At(args, "delegation")));
            AgentRunResponse result;
            try
            {
                result = agent.Run(Js.Str(Js.At(args, "prepared_prompt")) ?? "");
            }
            catch (IshException error)
            {
                SetUsageError(child, error);
                throw;
            }
            child["ok"] = true;
            child["prompt_tokens"] = result.PromptTokens;
            return result.Content;
        }

        var calls = 0;
        ModelResponse ParentModel(HostModelRequest request, ModelChunks chunks)
        {
            calls++;
            if (calls == 1)
                return UsageReply(null, 10, new ToolCall { Id = "call_1", Name = "task", Arguments = new JsonObject { ["subagent_name"] = "reviewer", ["prompt"] = "Review" } });
            return UsageReply("parent done", 10);
        }

        var parent = new Agent(modelHandler: ParentModel, subagents: [new Subagent("reviewer", "Reviews", Reviewer)],
            maxTotalTokens: maxTotalTokens, onBudgetExceeded: onBudgetExceeded);
        AgentRunResponse run;
        try
        {
            run = parent.Run("Review the API");
        }
        catch (IshException error)
        {
            return Js.Obj(("error_code", error.Code), ("child", child));
        }
        return Js.Obj(("content", run.Content), ("prompt_tokens", run.PromptTokens), ("total_tokens", run.TotalTokens), ("child", child));
    }

    /// <summary>A host subagent's run counts in the delegating run's totals, and the delegating run's budget bounds it.</summary>
    public static JsonNode HostSubagentUsage(JsonNode? testCase) =>
        Js.Obj(("unbounded", UsageParentRun()), ("bounded", UsageParentRun(15, BudgetExitPolicy.Raise)));

    private static JsonNode? UsageCountsOf(UsageCounts? counts) => counts is null ? null : Js.Obj(
        ("prompt_tokens", counts.PromptTokens), ("completion_tokens", counts.CompletionTokens),
        ("reasoning_tokens", counts.ReasoningTokens), ("total_tokens", counts.TotalTokens));

    private static JsonObject UsageJob(AsyncJob? job)
    {
        var usage = job?.Usage;
        return Js.Obj(("status", job?.Status), ("result", job?.Result),
            ("total", usage is null ? null : UsageCountsOf(usage.Total)),
            ("in_launching_run", usage is null ? null : UsageCountsOf(usage.InLaunchingRun)));
    }

    /// <summary>A fleet job whose function runs two nested runs with the job's `delegation` (7, then 5 prompt tokens). Launched by the host outside any
    /// run, all of it is the job's own. Launched by a run (its `launch_subagent` tool, from async_fleet.tool_definitions; the run's model is the
    /// mock, whose second answer waits `delay_seconds`), the job's first nested run finishes while that run lasts and counts in its totals; the
    /// second runs after it returned.</summary>
    public static JsonNode FleetJobUsage(JsonNode? testCase)
    {
        using var firstDone = new ManualResetEventSlim(false);
        using var parentReturned = new ManualResetEventSlim(false);
        var gateWait = false;
        JsonNode? carried = null;

        Func<HostModelRequest, ModelChunks, ModelResponse> WorkerModel(long tokens) => (_, _) => UsageReply($"part of {tokens}", tokens);

        object Worker(JsonObject args, Cancellation cancellation)
        {
            var delegation = Js.Clone(Js.At(args, "delegation"));
            var prompt = Js.Str(Js.At(args, "prompt")) ?? "";
            Volatile.Write(ref carried, Js.Obj(("depth", Js.Clone(Js.At(delegation, "depth"))), ("max_depth", Js.Clone(Js.At(delegation, "max_depth"))),
                ("chain", Js.Clone(Js.At(delegation, "chain")))));
            new Agent(name: "worker", modelHandler: WorkerModel(7), delegation: delegation).Run(prompt);
            firstDone.Set();
            // the mock holds the launching run's last answer until this signal (case: wait_for_signal)
            if (Volatile.Read(ref gateWait)) MockSignal("first_run_done");
            if (Volatile.Read(ref gateWait)) parentReturned.Wait(30000);
            new Agent(name: "worker", modelHandler: WorkerModel(5), delegation: Js.Clone(delegation)).Run(prompt);
            return "job done";
        }

        JsonObject outsideForm;
        var outside = new Fleet([new Subagent("worker", "Works", Worker)]);
        try
        {
            var launched = outside.Launch("worker", "work");
            outside.Drain(timeoutSeconds: 30);
            var listed = outside.List();
            var got = outside.Get(launched.Job!.JobId);
            outsideForm = UsageJob(got);
            outsideForm["listed_equals_get"] = Js.Eq(Host.ToJson(listed[0]), Host.ToJson(got));
        }
        finally
        {
            outside.Close();
        }

        firstDone.Reset();
        Volatile.Write(ref gateWait, true);
        JsonObject insideForm;
        var inside = new Fleet([new Subagent("worker", "Works", Worker)]);
        try
        {
            var tools = Js.At(Host.Call("async_fleet.tool_definitions", Js.Obj(("handle", inside.Handle()))), "tools") as JsonArray ?? throw new InvalidOperationException("no tool definitions");
            var launch = tools.First(tool => Js.Str(Js.At(tool, "name")) == "launch_subagent");
            var modelConfig = Js.Obj(("provider", "openai_chat"), ("name", "gpt-4.1"), ("base_url", MockUrl()), ("api_key", "conformance-test-key"));
            var run = Host.Call("agent.run", Js.Obj(("name", "lead"), ("max_depth", 2), ("user_prompt", PromptOf(testCase)), ("model_config", modelConfig), ("tools", Js.Arr(launch))));
            var firstFinishedInRun = firstDone.IsSet;
            parentReturned.Set();
            inside.Drain(timeoutSeconds: 30);
            var job = inside.List()[0];
            insideForm = UsageJob(job);
            insideForm["parent_prompt_tokens"] = Js.Clone(Js.At(run, "prompt_tokens"));
            insideForm["parent_content"] = Js.Clone(Js.At(run, "content"));
            insideForm["first_run_finished_while_parent_ran"] = firstFinishedInRun;
            insideForm["delegation"] = Js.Clone(Volatile.Read(ref carried));
        }
        finally
        {
            parentReturned.Set();
            inside.Close();
        }
        return Js.Obj(("launched_outside_a_run", outsideForm), ("launched_by_a_run", insideForm));
    }

    /// <summary>Agent.Stream over the mock (the case's provider), whose first streamed answer fails with a retryable error after one chunk and whose
    /// retry answers: the token, reasoning and stream_retry events with their attempt.</summary>
    public static JsonNode StreamAttempts(JsonNode? testCase)
    {
        var modelConfig = Js.Obj(("provider", Js.Str(Js.At(testCase, "provider")) ?? "anthropic"),
            ("name", Js.Str(Js.At(testCase, "root_model")) ?? "claude-3-5-sonnet"), ("base_url", MockUrl()), ("api_key", "conformance-test-key"));
        var events = new JsonArray();
        JsonNode? content = null;
        using var stream = new Agent(modelConfig: modelConfig).Stream(PromptOf(testCase));
        foreach (var ev in stream)
        {
            var kind = ev.EventType;
            var data = Host.ToJson(ev.Data);
            if (kind is "token" or "reasoning")
            {
                events.Add(Js.Obj(("event_type", kind), ("data", data), ("attempt", ev.Attempt)));
            }
            else if (kind == "stream_retry")
            {
                events.Add(Js.Obj(("event_type", kind),
                    ("data", Js.Obj(("attempt", Js.At(data, "attempt")), ("reason", Js.At(data, "reason")), ("status", Js.At(data, "status")))),
                    ("attempt", ev.Attempt)));
            }
            else if (kind == "done")
            {
                content = data is JsonObject ? Js.Clone(Js.At(data, "content")) : null;
            }
        }
        return Js.Obj(("events", events), ("content", content));
    }

    /// <summary>A host model function keeps its chunk sender and answers; a chunk sent after the run ended is refused with chunk_refused, details
    /// {status, reason}.</summary>
    public static JsonNode ChunkRefused(JsonNode? testCase)
    {
        var kept = new List<ModelChunks>();
        ModelResponse Model(HostModelRequest request, ModelChunks chunks)
        {
            kept.Add(chunks);
            chunks.Send("on time");
            return new ModelResponse { Content = "done" };
        }

        var result = new Agent(modelHandler: Model).Run("go");
        try
        {
            kept[0].Send("too late");
        }
        catch (IshException error)
        {
            JsonNode? Member(string key) => error.RawDetails.TryGetValue(key, out var value) ? Js.FromEl(value) : null;
            return Js.Obj(("content", result.Content), ("code", error.Code), ("details", Js.Obj(("status", Member("status")), ("reason", Member("reason")))));
        }
        return Js.Obj(("content", result.Content), ("code", null), ("details", null));
    }
}
