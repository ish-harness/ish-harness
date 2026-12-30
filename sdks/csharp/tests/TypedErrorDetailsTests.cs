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
    public static void TheCauseOfAFailureEnvelopeIsTheInnerException()
    {
        var error = Check.Throws<Ish.Harness.Errors.IshException>(() => Ish.Harness.Runtime.OpenEnvelope("""{"ok":false,"error":"no","code":"decode_failed","details":{},"cause":"why it failed"}"""), "cause");
        Check.That(error.InnerException?.Message == "why it failed", "cause");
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
        foreach (var (details, present) in new[] { ("""{"reason":"r","total_tokens":7,"total_cost_usd":0.5,"kind":4}""", true), ("""{"kind":"x"}""", false) })
        {
            var raised = Check.Throws<Ish.Harness.Errors.BudgetExceededError>(() => Ish.Harness.Runtime.OpenEnvelope(
                "{\"ok\":false,\"error\":\"x\",\"code\":\"budget_exceeded\",\"details\":" + details + "}"), "budget");
            if (present) Check.That(raised.Details is { Reason: "r", Kind: null, TotalTokens: 7, TotalCostUsd: 0.5 }, "values");
            else Check.That(raised.Details is null, "no typed details without a required member");
        }
    }

    [Test]
    public static void TheRecordOfAnErrorTheCallerMadeIsItsDetailsAsGiven()
    {
        var details = new Ish.Harness.Errors.BudgetExceededDetails { Kind = "x" }; // no required member
        var made = new Ish.Harness.Errors.BudgetExceededError("spent", details);
        Check.That(ReferenceEquals(details, made.Details), "the record itself");
        details.Reason = "changed after";
        Check.Equal("reason=changed after,kind=x", string.Join(",", made.RawDetails.Select(member => member.Key + "=" + member.Value.GetString()).OrderByDescending(text => text)),
            "raw details are written when read, and hold what was set and nothing else");
    }

    [Test]
    public static void ATypedErrorRaisedInAToolArrivesWithItsCodeMessageAndDetails()
    {
        var tool = new Tool("echo", "Echo", "", (System.Text.Json.Nodes.JsonObject _, Cancellation _) =>
            throw new Ish.Harness.Errors.BudgetExceededError("spent", new Ish.Harness.Errors.BudgetExceededDetails { Kind = "x" }));
        var agent = new Agent(tools: [tool], toolErrors: "raise", modelHandler: (Ish.Harness.Types.HostModelRequest _, ModelChunks _) =>
            new Ish.Harness.Types.ModelResponse { ToolCalls = [System.Text.Json.JsonSerializer.Deserialize<Ish.Harness.Types.ToolCall>("""{"id":"call_1","name":"echo","arguments":{}}""")!] });
        var arrived = Check.Throws<Ish.Harness.Errors.BudgetExceededError>(() => agent.Run("x"), "the tool's error");
        Check.That(arrived is { Code: "budget_exceeded", Message: "spent", Details: null } && arrived.RawDetails["kind"].GetString() == "x", "code, message, details");
    }
}
