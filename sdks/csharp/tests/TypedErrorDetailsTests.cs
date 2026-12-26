namespace Ish.Harness.Tests;
public static class TypedErrorDetailsTests
{
    [Test]
    public static void TypedErrorDetailsFollowTheCatalogue()
    {
        foreach (var (details, present) in new[] { ("""{"reason":"r","total_tokens":7,"total_cost_usd":0.5,"kind":4}""", true), ("""{"reason":"r"}""", false) })
        {
            var raised = Check.Throws<Ish.Harness.Errors.BudgetExceededError>(() => Ish.Harness.Runtime.OpenEnvelope(
                "{\"ok\":false,\"error\":\"x\",\"code\":\"budget_exceeded\",\"details\":" + details + "}"), "budget");
            Check.That((raised.Details is not null) == present, "presence");
            if (present) Check.That(raised.Details is { Reason: "r", TotalTokens: 7, TotalCostUsd: 0.5, Kind: null }, "members");
        }
    }
}
