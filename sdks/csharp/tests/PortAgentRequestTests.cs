using System.Text.Json;
using static Ish.Harness.Tests.PortSupport;

namespace Ish.Harness.Tests;

/// <summary>Ports of the agent request, host model and context mounting assertions of sdks/csharp/tests/Program.cs.
/// See sdks/generator/TEST_PORT_LEDGER.md.</summary>
public static class PortAgentRequestTests
{
    private static JsonElement ObjectSchema() => J("{\"type\":\"object\"}");

    private static JsonElement Payload(AgentRunRequest request) => El(IshClient.AgentPayload(request));

    // Program.cs:111 and :121
    [Test]
    public static void PortContextOffloadDefaultsAreOmittedForRust()
    {
        var defaults = Payload(new AgentRunRequest { ContextOffload = new ContextOffloadOptions() }).GetProperty("context_offload");
        Check.That(!defaults.TryGetProperty("max_bytes", out _) && !defaults.TryGetProperty("offload_dir", out _) && !defaults.TryGetProperty("preview_chars", out _),
            "context offload defaults should be omitted for Rust to apply");
        var explicitOptions = Payload(new AgentRunRequest { ContextOffload = new ContextOffloadOptions { MaxBytes = 2048 } }).GetProperty("context_offload");
        Check.That(explicitOptions.GetProperty("max_bytes").GetInt32() == 2048 && !explicitOptions.TryGetProperty("offload_dir", out _) && !explicitOptions.TryGetProperty("preview_chars", out _),
            "context offload should preserve explicit overrides and omit the remaining Rust defaults");
    }

    // Program.cs:174
    [Test]
    public static void PortNegativeAgentOptionsReachRustNormalization()
    {
        using var client = new IshClient();
        var request = new AgentRunRequest
        {
            // a provider outside the schema enum travels as an extra member, so Rust is the one to refuse it
            Model = new ModelConfig { Name = "test", Timeout = -1, Extra = new() { ["provider"] = "unsupported-provider" } },
            UserPrompt = "negative options",
            VirtualizeThreshold = -1,
            ContextOffload = new ContextOffloadOptions { MaxBytes = -1, OffloadDirectory = "artifacts", PreviewChars = -1 },
            TombstoneThreshold = -1,
            ContextCompaction = true,
            CompactionTurnThreshold = -1,
            ArtifactBarrier = true,
            ExpectedArtifacts = ["required.txt"],
            MaxArtifactRetries = -1,
        };
        var error = Check.Throws<IshException>(() => client.Run(request), "unsupported provider");
        Check.Equal("Unsupported model provider 'unsupported-provider'", error.Message, "Rust error for the unsupported provider");
    }

    // Program.cs:589
    [Test]
    public static void PortContextToolsReplaceACollidingUserToolAndKeepTheSystemPrompt()
    {
        using var client = new IshClient();
        using var context = new ContextStore(client);
        var userBlackboardCalls = 0;
        var request = new AgentRunRequest
        {
            PassByReference = true,
            Context = context,
            SystemPrompt = "Base instructions",
            InitialSourceData = J("{\"seed\":\"shared\"}"),
            Tools = [new AgentTool
            {
                Name = "blackboard",
                Description = "User collision should be replaced by the shared context tool.",
                Parameters = ObjectSchema(),
                ExecuteAsync = (_, _) => { userBlackboardCalls++; return ValueTask.FromResult<object?>("user collision"); },
            }],
        };
        var (_, modelRequests) = RunMockModel(client, request, step => step == 0 ? MockToolCall("blackboard", new { }) : MockFinal("done"));
        Check.Equal("Base instructions", SystemPromptOf(modelRequests[0]), "an empty context block must not change the exact system prompt");
        Check.Equal(0, userBlackboardCalls, "the shared context tool must take precedence over a colliding user tool");
        var expected = new[] { "blackboard", "grep_context", "list_context", "read_context", "read_context_slice", "write_context" };
        Check.That(ToolNamesOf(modelRequests[0]).SequenceEqual(expected), $"context tool names: {string.Join(",", ToolNamesOf(modelRequests[0]))}");
    }

    // Program.cs:614
    [Test]
    public static void PortDuplicateToolNamesAreRejectedByRustPlanning()
    {
        using var client = new IshClient();
        ExpectIshError(() => client.Run(new AgentRunRequest
        {
            UserPrompt = "run",
            Tools =
            [
                new AgentTool { Name = "duplicate", Parameters = ObjectSchema() },
                new AgentTool { Name = "duplicate", Parameters = ObjectSchema() },
            ],
            ModelCallbackAsync = (_, _) => throw new InvalidOperationException("model ran despite Rust planning failure"),
        }), "Duplicate tool name: duplicate", "duplicate tools");
    }

    // Program.cs:632
    [Test]
    public static void PortToolWithoutAHostCallbackIsRejectedBeforeTheModelRuns()
    {
        using var client = new IshClient();
        ExpectIshError(() => client.Run(new AgentRunRequest
        {
            UserPrompt = "run",
            Tools = [new AgentTool { Name = "orphan", Parameters = ObjectSchema() }],
            ModelCallbackAsync = (_, _) => throw new InvalidOperationException("model ran despite the missing callback"),
        }), "no callback registered for tool 'orphan'", "tool without a callback");
    }

    // Program.cs:646
    [Test]
    public static void PortSharedContextRefreshesThePromptAndProjectsKeys()
    {
        using var client = new IshClient();
        using var context = new ContextStore(client);
        var request = new AgentRunRequest { PassByReference = true, Context = context, SystemPrompt = "Base instructions" };
        context.Set(new ContextSetRequest { Key = "cross-run", Value = "retained" });
        var (_, second) = RunMockModel(client, request, _ => MockFinal("done"));
        var expectedPrompt = client.PromptAssemble(new PromptAssembleRequest { BaseInstructions = "Base instructions", ContextBlock = context.Prompt() }).Prompt;
        Check.That(SystemPromptOf(second[0]) == expectedPrompt && SystemPromptOf(second[0]).Contains("cross-run", StringComparison.Ordinal),
            "the system prompt did not refresh from the updated Rust-backed context");
        var (_, projection) = RunMockModel(client, request with { SystemPrompt = "Projected instructions", ContextKeys = ["cross-run"] }, _ => MockFinal("done"));
        var projected = SystemPromptOf(projection[0]);
        Check.That(projected.Contains("### Shared Context: `cross-run`\nretained", StringComparison.Ordinal) && !projected.Contains("Shared Context Active", StringComparison.Ordinal),
            "context keys were not projected without the full context block");
        var persisted = context.Get(new ContextGetRequest { Key = "cross-run" });
        Check.That(persisted is not null && persisted.Value?.ToString() == "retained", "the Rust-backed context did not retain the value across request reuse");
    }

    // Program.cs:667
    [Test]
    public static void PortPassByReferenceWithoutAContextCreatesNoContextTools()
    {
        using var client = new IshClient();
        var (_, modelRequests) = RunMockModel(client, new AgentRunRequest { PassByReference = true }, _ => MockFinal("done"));
        Check.That(!ToolNamesOf(modelRequests[0]).Contains("blackboard"), "a run without a caller-supplied context created a context");
    }

    // Program.cs:709
    [Test]
    public static void PortHostModelCallbackCompletesAToolTurnThroughRust()
    {
        using var client = new IshClient();
        var seen = new List<JsonElement>();
        var calls = 0;
        var request = new AgentRunRequest
        {
            Model = new ModelConfig { Name = "host-fixture", Temperature = 0.25 },
            SystemPrompt = "Use the lookup tool, then report its result.",
            UserPrompt = "Look up value",
            StructuredOutputSchema = J("{\"type\":\"object\",\"properties\":{\"answer\":{\"type\":\"string\"}},\"required\":[\"answer\"]}"),
            ModelCallbackAsync = (modelRequest, _) =>
            {
                seen.Add(modelRequest.Clone());
                calls++;
                object response = calls == 1
                    ? new
                    {
                        content = (string?)null,
                        tool_calls = new[] { new { id = "call-1", name = "lookup", arguments = new { key = "value" } } },
                        prompt_tokens = 2, completion_tokens = 1, total_tokens = 3, latency_ms = 0.1, provider = "host", model = "fixture",
                    }
                    : MockFinal("{\"answer\":\"host callback completed\"}");
                return ValueTask.FromResult<object?>(response);
            },
            Tools = [new AgentTool
            {
                Name = "lookup",
                Description = "Lookup a value",
                Parameters = J("{\"type\":\"object\",\"properties\":{\"key\":{\"type\":\"string\"}},\"required\":[\"key\"]}"),
                ExecuteAsync = (arguments, _) =>
                {
                    Check.Equal("value", arguments.GetProperty("key").GetString(), "host tool arguments");
                    return ValueTask.FromResult<object?>("found value");
                },
            }],
        };
        var result = client.Run(request);
        Check.That(result.GetProperty("content").GetString() == "{\"answer\":\"host callback completed\"}" && calls == 2, "the host model did not complete a tool-use turn through Rust");
        var first = seen[0];
        var function = first.GetProperty("tools")[0].GetProperty("function");
        Check.That(first.GetProperty("messages").EnumerateArray().Last().GetProperty("content").GetString() == "Look up value"
                   && function.GetProperty("name").GetString() == "lookup"
                   && function.GetProperty("parameters").GetProperty("required")[0].GetString() == "key"
                   && first.GetProperty("options").GetProperty("temperature").GetDouble() == 0.25
                   && first.GetProperty("output_schema").GetProperty("type").GetString() == "object"
                   && first.GetProperty("output_schema").GetProperty("properties").GetProperty("answer").GetProperty("type").GetString() == "string"
                   && first.GetProperty("output_schema").GetProperty("required")[0].GetString() == "answer",
            "the host model did not receive messages, options, tool schema and output schema in the shared request");
    }

    // Program.cs:764
    [Test]
    public static void PortStreamingUsesTheSameHostModelCallbackContract()
    {
        using var client = new IshClient();
        var seen = new List<JsonElement>();
        var request = new AgentRunRequest
        {
            Model = new ModelConfig { Name = "host-fixture" },
            UserPrompt = "Stream from the host model",
            ModelCallbackAsync = (modelRequest, _) =>
            {
                seen.Add(modelRequest.Clone());
                return ValueTask.FromResult<object?>(MockFinal("host stream completed"));
            },
        };
        var events = Task.Run(async () =>
        {
            var collected = new List<JsonElement>();
            await foreach (var item in client.StreamAsync(request)) collected.Add(item.Clone());
            return collected;
        }).GetAwaiter().GetResult();
        Check.That(events.Any(item => item.ToString().Contains("host stream completed", StringComparison.Ordinal)), "the stream did not carry the host model response");
        Check.Equal("Stream from the host model", seen[^1].GetProperty("messages").EnumerateArray().Last().GetProperty("content").GetString(), "streamed model request prompt");
    }

    // Program.cs:812
    [Test]
    public static void PortSubagentTaskArgumentsAreNormalizedByRust()
    {
        using var client = new IshClient();
        var normalized = client.SubagentTaskNormalize(new SubagentTaskNormalizeRequest
        {
            Arguments = new Dictionary<string, object?> { ["subagent_type"] = "reviewer", ["description"] = "Check the diff", ["context"] = "ctx-1" },
        });
        Check.That(normalized.SubagentName == "reviewer" && normalized.Prompt == "Check the diff" && normalized.Context == "ctx-1",
            "Rust did not return the normalized subagent task arguments");
    }

    // Program.cs:820
    [Test]
    public static void PortStandaloneAgentRequestPlanBuildsTheHostSubagentTaskTool()
    {
        using var client = new IshClient();
        var plan = client.AgentRequestPlan(new AgentRequestPlanRequest
        {
            AgentName = "planner-check",
            Instructions = "Base instructions.",
            HostSubagents = [new Dictionary<string, object?> { ["name"] = "reviewer", ["description"] = "Reviews text" }],
        });
        Check.That(plan.SystemPrompt.Contains("- `reviewer`: Reviews text", StringComparison.Ordinal), $"the plan did not list the host subagent: {plan.SystemPrompt}");
        Check.That(plan.Tools.Count == 1 && plan.Tools[0]["name"]?.ToString() == "task", "the plan did not contain exactly the host-subagent task tool");
        Check.That(plan.HostSubagentNames.SequenceEqual(["reviewer"]), "the plan did not name the host subagent");
    }

    // Program.cs:882
    [Test]
    public static void PortDisposingARequestKeepsACallerOwnedContextOpen()
    {
        using var client = new IshClient();
        using var context = new ContextStore(client);
        var request = new AgentRunRequest { PassByReference = true, Context = context };
        request.Dispose();
        request.Dispose();
        context.Set(new ContextSetRequest { Key = "caller-owned", Value = "still-open" });
        Check.That(context.Get(new ContextGetRequest { Key = "caller-owned" }) is not null, "disposing the request closed a caller-owned context");
    }
}
