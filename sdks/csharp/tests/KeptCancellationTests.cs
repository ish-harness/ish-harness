namespace Ish.Harness.Tests;

public static class KeptCancellationTests
{
    [Test]
    public static void ARunStartedUnderAFunctionsCancellationEndsAfterTheFunctionReturned()
    {
        var agent = new Agent(modelHandler: (_, _) =>
        {
            Thread.Sleep(300);
            return new Ish.Harness.Types.ModelResponse { Content = "done" };
        });
        Task<AgentRunResponse>? started = null;
        using var persistence = new Persistence(mode: Ish.Harness.Types.WalMode.Memory);
        new SideEffect(persistence).Execute("intent", "step", "start", "stable_idempotency", (_, cancellation) =>
        {
            started = agent.RunAsync("x", cancellation);
            return true;
        });
        Check.That(started!.Wait(TimeSpan.FromSeconds(30)), "the nested run ended");
        Check.Equal("done", started.Result.Content, "its answer");
    }
}
