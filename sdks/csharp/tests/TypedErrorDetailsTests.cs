namespace Ish.Harness.Tests;
public static class TypedErrorDetailsTests
{
    [Test]
    public static void NonFiniteNumbersUseCoreTokens()
    {
        foreach (var (value, token) in new[] { (double.NaN, "NaN"), (double.PositiveInfinity, "Infinity"), (double.NegativeInfinity, "-Infinity") })
            Check.That(Ish.Harness.Codec.Encode(value) == token, "token");
    }

    [Test]
    public static void ADateIsRefusedByTheCore()
    {
        var error = Check.Throws<Ish.Harness.Errors.IshException>(() => Ish.Harness.Codec.Encode(DateTime.UnixEpoch), "date");
        Check.That(error.Code == "encode_failed", "code");
    }

    [Test]
    public static void TypedErrorDetailsFollowTheCatalogue()
    {
        foreach (var (details, present) in new[] { ("""{"reason":"r","total_tokens":7,"total_cost_usd":0.5,"kind":4}""", true), ("""{"reason":"r"}""", false) })
        {
            var raised = Check.Throws<Ish.Harness.Errors.BudgetExceededError>(() => Ish.Harness.Runtime.OpenEnvelope(
                "{\"ok\":false,\"error\":\"x\",\"code\":\"budget_exceeded\",\"details\":" + details + "}"), "budget");
            Check.That(raised.Details is { Reason: "r", Kind: null }, "members");
            if (present) Check.That(raised.Details is { TotalTokens: 7, TotalCostUsd: 0.5 }, "values");
        }
    }
}
