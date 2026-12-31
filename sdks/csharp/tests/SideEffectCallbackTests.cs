namespace Ish.Harness.Tests;

public static class SideEffectCallbackTests
{
    /// <summary>The function given to SideEffect.Execute is registered under the tool's name.</summary>
    [Test]
    public static void ASideEffectRunsTheFunctionGivenForItsTool()
    {
        using var persistence = new Persistence(mode: Ish.Harness.Types.WalMode.Memory);
        var calls = 0;
        new SideEffect(persistence).Execute("intent", "step", "send_email", "stable_idempotency", (args, cancel) =>
        {
            calls++;
            return new { sent = true };
        });
        Check.That(calls == 1, "calls");
    }
}
