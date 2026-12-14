using System.Text.Json;
using System.Text.Json.Nodes;
using static Ish.Harness.Tests.PortSupport;

namespace Ish.Harness.Tests;

/// <summary>A Runner runs agent.run with its typed options under the run's own fields, in every form.</summary>
public static class RunnerTests
{
    [Test]
    public static void RunnerRunsStreamsAndCloses()
    {
        var runner = new Runner(new RunnerOptions { ModelProvider = JsonModels.Json((_, _) => MockFinal("done")), MaxTurns = 3 });
        runner.SourceData = new Dictionary<string, string> { ["k"] = "v" };
        var run = new RunnerRunRequest { AgentName = "runner-agent", SystemPrompt = "sys", UserPrompt = "go" };
        var result = runner.Run(run);
        Check.That(result.Content == "done" && result.TraceId.Length > 0 && result.History.Count > 0, "a runner returns Rust's result");
        Check.That(runner.CurrentHistory.Count == result.History.Count, "the runner keeps the history of the last run");
        var asyncResult = runner.RunAsync(run).GetAwaiter().GetResult();
        Check.That(asyncResult.Content == "done", "the asynchronous run gives the same result");
        Check.That(runner.Stream(run).Any(), "the pull stream yields events");
        runner.Close();
        var refused = false;
        try { runner.Run(run); } catch (InvalidOperationException) { refused = true; }
        Check.That(refused, "a closed runner refuses runs");
    }

    [Test]
    public static void RunnerRefusesWhatItCannotServe()
    {
        var primitive = false;
        try { _ = new Runner(new RunnerOptions { Primitives = new Dictionary<string, object> { ["x"] = 1 } }); } catch (InvalidArgumentException refused) { primitive = refused.Message.Contains("primitive 'x' must be a Tool, SubagentDefinition, HostSubagent or Subagent, not number"); }
        Check.That(primitive, "a runner refuses a numeric primitive");
    }
    [Test]
    public static void RunnerLifecycleHookIsCalledByItsRuns()
    {
        var events = new List<string>();
        var runner = new Runner(new RunnerOptions
        {
            ModelProvider = JsonModels.Json((_, _) => MockFinal("done")),
            Lifecycle = request => { events.Add(request.GetProperty("event").GetString() ?? ""); return null; },
        });
        Check.That(runner.Run(new RunnerRunRequest { UserPrompt = "go" }).Content == "done", "the run finishes");
        Check.That(events.Count > 0, "the runner's blocking lifecycle hook is called");
        var asyncEvents = new List<string>();
        var asyncRunner = new Runner(new RunnerOptions
        {
            ModelProvider = JsonModels.Json((_, _) => MockFinal("done")),
            LifecycleAsync = request => { asyncEvents.Add(request.GetProperty("event").GetString() ?? ""); return ValueTask.FromResult<JsonElement?>(null); },
        });
        asyncRunner.RunAsync(new RunnerRunRequest { UserPrompt = "go" }).GetAwaiter().GetResult();
        Check.That(asyncEvents.Count > 0, "the runner's asynchronous lifecycle hook is called");
    }

    [Test]
    public static void DelegationScopeRestoresThePreviousDelegation()
    {
        using (AgentDelegation.WithDelegation(JsonNode.Parse("""{"agent":"parent"}""")))
        {
            AgentDelegation.DelegationScope inner = AgentDelegation.WithDelegation(JsonNode.Parse("""{"agent":"child"}"""));
            Check.That(AgentDelegation.DelegationFromContext()?["agent"]?.GetValue<string>() == "child", "the scope's delegation is in effect");
            inner.Dispose();
            inner.Dispose();
            Check.That(AgentDelegation.DelegationFromContext()?["agent"]?.GetValue<string>() == "parent", "disposing restores the previous delegation");
        }
        Check.That(AgentDelegation.DelegationFromContext() is null, "no delegation outside every scope");
    }
    [Test]
    public static void AgentRequestCopyConstructorKeepsMembersAndCallbacks()
    {
        LifecycleHook hook = _ => null;
        var original = new AgentRequest { UserPrompt = "go", MaxTurns = 2, Lifecycle = hook };
        var copy = new AgentRequest(original);
        Check.That(copy.UserPrompt == "go" && copy.MaxTurns == 2 && copy.Lifecycle == hook, "the copy has the members and callbacks");
        var changed = copy with { UserPrompt = "other" };
        Check.That(changed.Lifecycle == hook && copy.UserPrompt == "go", "with copies through the same constructor");
    }
}
