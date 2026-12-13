using System.Reflection;
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.RegularExpressions;

namespace Ish.Harness.Tests;

/// <summary>Typed errors (one IshException subclass per type of crates/ish-core/schemas/error-codes.json, chosen by the
/// envelope's code) and host-callback cause identity: InnerException is exactly the exception the host callback threw,
/// found by the envelope's details.callback_id.</summary>
public static class ErrorTests
{
    private sealed class HostFailed(string message) : Exception(message);

    private static JsonElement Catalogue()
    {
        for (var dir = Directory.GetCurrentDirectory(); dir is not null; dir = Path.GetDirectoryName(dir))
        {
            var path = Path.Combine(dir, "crates", "ish-core", "schemas", "error-codes.json");
            if (File.Exists(path)) return Check.Json(File.ReadAllText(path));
        }
        throw new CheckFailed("crates/ish-core/schemas/error-codes.json not found above the working directory");
    }

    private static IshException FromEnvelope(string envelope) =>
        (IshException)typeof(IshException).GetMethod("FromEnvelope", BindingFlags.NonPublic | BindingFlags.Static)!
            .Invoke(null, [Check.Json(envelope), envelope, null])!;

    [Test]
    public static void EveryCatalogueCodeSurfacesAsItsTypedException()
    {
        var codes = Catalogue().GetProperty("codes");
        var count = 0;
        foreach (var entry in codes.EnumerateObject())
        {
            var typeName = entry.Value.GetProperty("type").GetString() + "Exception";
            var type = typeof(IshException).Assembly.GetType($"Ish.Harness.{typeName}") ?? throw new CheckFailed($"no type {typeName} for {entry.Name}");
            Check.That(type.IsSubclassOf(typeof(IshException)), $"{typeName} derives from IshException");
            var declared = (IReadOnlyList<string>)type.GetField("Codes", BindingFlags.NonPublic | BindingFlags.Static)!.GetValue(null)!;
            Check.That(declared.Contains(entry.Name), $"{typeName}.Codes lists {entry.Name}");
            var error = FromEnvelope($$$"""{"ok":false,"error":"boom {{{entry.Name}}}","code":"{{{entry.Name}}}","details":{"callback_kind":"tool","callback_name":"t"}}""");
            Check.Equal(type, error.GetType(), $"type of code {entry.Name}");
            Check.Equal(entry.Name, error.Code, "code");
            Check.Equal($"boom {entry.Name}", error.Message, "message");
            Check.Equal("tool", error.CallbackKind, "callback kind");
            Check.Equal("t", error.CallbackName, "callback name");
            Check.That(error.CallbackId is null && error.InnerException is null, "no callback id, no cause");
            count++;
        }
        Check.That(count > 30, $"catalogue has {count} codes");
        var unknown = FromEnvelope("""{"ok":false,"error":"x","code":"not_a_catalogue_code"}""");
        Check.Equal(typeof(IshException), unknown.GetType(), "an unknown code is the base IshException");
        var bare = FromEnvelope("""{"ok":false,"error":"x"}""");
        Check.Equal(typeof(IshException), bare.GetType(), "no code is the base IshException");
    }

    [Test]
    public static void TypedDetailMembersReadTheEnvelopeDetails()
    {
        var budget = (BudgetExceededException)FromEnvelope(
            """{"ok":false,"error":"b","code":"budget_exceeded","details":{"kind":"budget_exceeded","reason":"r","total_tokens":7,"total_cost_usd":0.5,"callback_id":12}}""");
        Check.Equal(("budget_exceeded", "r", 7L, 0.5), (budget.Kind, budget.Reason, budget.TotalTokens, budget.TotalCostUsd), "budget details");
        Check.Equal(12L, budget.CallbackId, "callback id");
        var host = (HostCallbackFailedException)FromEnvelope("""{"ok":false,"error":"h","code":"host_callback_failed","details":{"message":"inner text"}}""");
        Check.Equal("inner text", host.DetailMessage, "details.message is DetailMessage (Message is the error text)");
        Check.Equal("h", host.Message, "message");
    }

    [Test]
    public static void ApprovalRequiredFromAnAgentRunCarriesAllSixFields()
    {
        using var client = new IshClient();
        var request = new AgentRequest
        {
            AgentName = "cs-approval", SystemPrompt = "x", UserPrompt = "deploy it",
            Tools = [new Tool { Name = "deploy", Description = "Deploys", RequiresApproval = true, ExecuteAsync = (_, _) => ValueTask.FromResult<object?>("deployed") }],
        };
        var error = Check.Throws<ApprovalRequiredException>(() => PortSupport.RunMockModel(client, request,
            step => step == 0 ? PortSupport.MockToolCall("deploy", new { target = "prod" }) : PortSupport.MockFinal("never")), "approval");
        Check.Equal("approval_required", error.Code, "code");
        Check.That(error.SnapshotId!.StartsWith("snap_", StringComparison.Ordinal), $"snapshot id: {error.SnapshotId}");
        Check.That(error.Reason!.Contains("deploy", StringComparison.Ordinal), $"reason: {error.Reason}");
        Check.Equal("Approval required: " + error.Reason, error.Message, "the message is Rust's approval text");
        Check.Equal("deploy", error.Action!.Value.GetProperty("name").GetString(), "action name");
        Check.Equal("prod", error.Action!.Value.GetProperty("arguments").GetProperty("target").GetString(), "action arguments");
        Check.That(error.History is { ValueKind: JsonValueKind.Array } history && history.GetArrayLength() > 0, $"history: {error.History}");
        Check.That(error.SourceData is { ValueKind: JsonValueKind.Object }, $"source data: {error.SourceData}");
        Check.That(error.InheritedSourceData is { ValueKind: JsonValueKind.Object }, $"inherited source data: {error.InheritedSourceData}");
        Check.That(error.InnerException is null, "no host callback failed");

        var cause = new InvalidOperationException("why");
        var signal = new ApprovalRequiredException("Approval required: needs a human",
            new { snapshot_id = "snap-1", reason = "needs a human", action = Check.Json("""{"tool":"deploy"}""") }, cause);
        Check.Equal(("snap-1", "needs a human", "Approval required: needs a human", "approval_required"), (signal.SnapshotId, signal.Reason, signal.Message, signal.Code), "the host-facing (message, details) constructor");
        Check.Equal("deploy", signal.Action!.Value.GetProperty("tool").GetString(), "the details are typed through the generated accessors");
        Check.That(ReferenceEquals(cause, signal.InnerException), "the cause is kept");
    }

    [Test]
    public static void BudgetExceededFromAnAgentRunIsTyped()
    {
        using var client = new IshClient();
        var request = new AgentRequest { AgentName = "cs-budget", SystemPrompt = "x", UserPrompt = "go", MaxTotalTokens = 1, OnBudgetExceeded = "raise" };
        var error = Check.Throws<BudgetExceededException>(() => PortSupport.RunMockModel(client, request, _ => PortSupport.MockFinal("done")), "budget");
        Check.Equal("budget_exceeded", error.Code, "code");
        Check.That(error.Reason?.Contains("Token budget", StringComparison.Ordinal) == true, $"reason: {error.Reason}");
        Check.Equal(2L, error.TotalTokens, "total tokens");
        Check.That(error.TotalCostUsd is not null, "total cost");
    }

    [Test]
    public static void DefaultTraceIdIsTrPlus32Hex()
    {
        using var client = new IshClient();
        var (result, _) = PortSupport.RunMockModel(client, new AgentRequest { AgentName = "cs-trace", SystemPrompt = "x", UserPrompt = "hi" },
            _ => PortSupport.MockFinal("done"));
        var traceId = result.GetProperty("trace_id").GetString() ?? "";
        Check.That(Regex.IsMatch(traceId, "^tr_[0-9a-f]{32}$"), $"trace id: {traceId}");
    }

    [Test]
    public static void AFailingWorkflowStepIsExactlyTheInnerException()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client);
        var thrown = new HostFailed("card declined");
        var request = new WorkflowCallbackStepRunRequest { Handle = store.Handle, WorkflowId = "identity", StepName = "charge", StepKey = "charge-1", Input = new { v = 1 } };
        var error = Check.Throws<IshException>(() => client.WorkflowCallbackStepRunHandler(request, (Func<JsonElement, object?>)(_ => throw thrown)), "failing step");
        Check.That(ReferenceEquals(error.InnerException, thrown), $"inner exception: {error.InnerException?.GetType().Name ?? "none"} ({error.ResponseJson})");
        Check.Equal(("step", "charge"), (error.CallbackKind, error.CallbackName), "callback kind and name");
        Check.That(error.CallbackId is > 0, "callback id");
    }

    [Test]
    public static void AFailingGraphStepIsExactlyTheInnerException()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client);
        var thrown = new HostFailed("graph step failed");
        var graph = new WorkflowGraphBuilder().Entry("a").AddStep("a", "a").AddEdge("a", "END").Build();
        var error = Check.Throws<IshException>(() => client.WorkflowGraphRunHandlers(new WorkflowGraphRunRequest
        {
            Handle = store.Handle, WorkflowId = "identity-graph", Graph = graph, InitialState = new Dictionary<string, object?>(),
        }, new Dictionary<string, StepHandler> { ["a"] = (_, _) => throw thrown }), "failing graph step");
        Check.That(ReferenceEquals(error.InnerException, thrown), $"inner exception: {error.InnerException?.GetType().Name ?? "none"} ({error.ResponseJson})");
        Check.That(error.CallbackId is > 0, "callback id");
    }

    [Test]
    public static void AFailingA2AEndpointIsExactlyTheInnerException()
    {
        using var client = new IshClient();
        using var router = new A2ARouter(client);
        var thrown = new HostFailed("endpoint failed");
        router.RegisterEndpoint("broken", (_, _) => throw thrown);
        var error = Check.Throws<IshException>(() => router.Request("client", "broken", "delegate", null), "failing endpoint");
        Check.That(ReferenceEquals(error.InnerException, thrown), $"inner exception: {error.InnerException?.GetType().Name ?? "none"} ({error.ResponseJson})");
        Check.That(error.CallbackId is > 0, "callback id");
    }

    [Test]
    public static void AFailingTransactionalSideEffectIsExactlyTheInnerException()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client);
        var thrown = new HostFailed("charge failed");
        using var effects = new TransactionalSideEffect(store);
        var error = Check.Throws<IshException>(() => effects.Execute(
            new TransactionalSideEffectRunRequest { IntentId = "intent-identity", StepId = "step", IdempotencyKey = "key-identity", ToolName = "charge",
                Arguments = new JsonObject { ["amount"] = 1 }, CapabilityTier = TransactionalSideEffectRunRequestCapabilityTier.StableIdempotency },
            _ => throw thrown), "failing side effect");
        Check.That(ReferenceEquals(error.InnerException, thrown), $"inner exception: {error.InnerException?.GetType().Name ?? "none"} ({error.ResponseJson})");
        Check.Equal("charge", error.CallbackName, "callback name");
    }

    [Test]
    public static void ARecoveredToolFailureIsNotAttached()
    {
        using var client = new IshClient();
        var request = new AgentRequest
        {
            AgentName = "cs-recovered", SystemPrompt = "x", UserPrompt = "go", MaxTotalTokens = 3, OnBudgetExceeded = "raise",
            Tools = [new Tool { Name = "flaky", Description = "Fails", ExecuteAsync = (_, _) => throw new HostFailed("tool exploded") }],
        };
        // The tool failure is shown to the model (recovered); the run then fails on its budget, which no callback caused.
        var error = Check.Throws<BudgetExceededException>(() => PortSupport.RunMockModel(client, request,
            step => step == 0 ? PortSupport.MockToolCall("flaky", new { }) : PortSupport.MockFinal("done")), "budget after a recovered tool failure");
        Check.That(error.InnerException is null && error.CallbackId is null, $"a recovered failure is not the cause: {error.InnerException}");
    }
}
