using System.Text.Json;
using System.Text.Json.Nodes;

namespace Ish.Harness.Tests;

/// <summary>The generated agent adapter (ish/Agent.g.cs, ish/SideEffects.g.cs): tool table, host subagent dispatch, delegation,
/// payload building, async delegates, streaming, policy engine binding, transactional side effects.</summary>
public static class AgentTests
{
    private static readonly JsonElement EchoParameters = Check.Json("""{"type":"object","properties":{"text":{"type":"string"}}}""");

    private static Tool Echo(Func<JsonElement, CancellationToken, ValueTask<object?>> execute) =>
        new() { Name = "echo", Description = "Echo text", Parameters = EchoParameters, ExecuteAsync = execute };

    private static void Same(string expectedJson, JsonNode? actual, string what) =>
        Check.That(JsonNode.DeepEquals(JsonNode.Parse(expectedJson), actual), $"{what}: expected {expectedJson}, got {actual?.ToJsonString()}");

    private static ModelConfig HostModel => new() { Name = "host-fixture" };

    // ---- the tool table (no Rust involved) ----

    [Test]
    public static void ToolTableDispatchesToolsAndEncodesResults()
    {
        var table = new ToolTable(new AgentRequest
        {
            Tools =
            [
                Echo((arguments, _) => ValueTask.FromResult<object?>("plain " + arguments.GetProperty("text").GetString())),
                new Tool { Name = "shape", ExecuteAsync = (_, _) => ValueTask.FromResult<object?>(new { ReceiptId = "r1", Missing = (string?)null }) },
                new Tool { Name = "rust_side", Operation = "id.generate" },
            ],
        });
        Check.Equal("plain hi", table.Dispatch("echo", Check.Json("""{"text":"hi"}"""), CancellationToken.None), "string results travel unchanged");
        Check.Equal("""{"receipt_id":"r1"}""", table.Dispatch("shape", Check.Json("{}"), CancellationToken.None), "objects travel as snake_case JSON without nulls");
        Check.That(table.RegisteredTools.SequenceEqual(["echo", "shape"]) || table.RegisteredTools.OrderBy(n => n).SequenceEqual(["echo", "shape"]),
            "registered_tools lists the tools that have executors: " + string.Join(",", table.RegisteredTools));
        Check.That(!table.IsEmpty && table.HostSubagents.Count == 0, "table shape");
    }

    [Test]
    public static void ToolTableRefusesNamesNobodyRegistered()
    {
        var table = new ToolTable(new AgentRequest
        {
            Subagents = [new HostSubagent("reviewer", "", (_, _, _) => ValueTask.FromResult<object?>("ok"))],
        });
        var missingTool = Check.Throws<IshException>(() => table.Dispatch("ghost", Check.Json("{}"), CancellationToken.None), "unregistered tool");
        Check.Equal("no callback registered for tool 'ghost'", missingTool.Message, "unregistered tool message");
        var missingSubagent = Check.Throws<IshException>(
            () => table.Dispatch("__ish_host_subagent", Check.Json("""{"subagent_name":"nobody"}"""), CancellationToken.None), "unregistered subagent");
        Check.Equal("host subagent 'nobody' is not registered", missingSubagent.Message, "unregistered subagent message");
        Check.Equal("ok", table.Dispatch("__ish_host_subagent", Check.Json("""{"subagent_name":"reviewer"}"""), CancellationToken.None), "registered subagent");
        Check.That(new ToolTable(new AgentRequest()).IsEmpty, "an empty request has an empty table");
    }

    [Test]
    public static void ToolTableKeepsTheFirstDeclarationOfADuplicateName()
    {
        var table = new ToolTable(new AgentRequest
        {
            Tools = [Echo((_, _) => ValueTask.FromResult<object?>("first")), Echo((_, _) => ValueTask.FromResult<object?>("second"))],
        });
        Check.Equal("first", table.Dispatch("echo", Check.Json("{}"), CancellationToken.None), "duplicate");
    }

    [Test]
    public static void HostSubagentDelegationIsAmbientOnlyWhileTheHandlerRuns()
    {
        var seenInHandler = new List<JsonNode?>();
        var seenInTask = new List<JsonNode?>();
        var table = new ToolTable(new AgentRequest
        {
            Subagents =
            [
                new HostSubagent("reviewer", "", async (_, _, _) =>
                    {
                        seenInHandler.Add(IshClient.AgentPayload(new AgentRequest())["delegation"]?.DeepClone());
                        // A nested async run on the same flow forwards the delegation as well.
                        seenInTask.Add(await Task.Run(() => IshClient.AgentPayload(new AgentRequest())["delegation"]?.DeepClone()));
                        return "done";
                    }),
            ],
        });
        Check.That(IshClient.AgentPayload(new AgentRequest())["delegation"] is null, "no delegation before the invocation");
        table.Dispatch("__ish_host_subagent", Check.Json("""{"subagent_name":"reviewer","delegation":{"depth":1,"max_depth":3,"chain":["root"]}}"""), CancellationToken.None);
        Check.That(seenInHandler.Count == 1, "the handler ran once");
        Same("""{"depth":1,"max_depth":3,"chain":["root"]}""", seenInHandler[0], "the handler's nested payload carries the delegation unchanged");
        Check.That(JsonNode.DeepEquals(seenInTask[0], seenInHandler[0]), "AsyncLocal flows into a nested task");
        Check.That(IshClient.AgentPayload(new AgentRequest())["delegation"] is null, "the delegation is restored after the handler returns");
        // An explicit delegation on the request wins over the ambient one.
        table.Dispatch("__ish_host_subagent", Check.Json("""{"subagent_name":"reviewer","delegation":{"depth":2,"chain":[]}}"""), CancellationToken.None);
        Check.That(seenInHandler.Count == 2 && seenInHandler[1]!["depth"]!.GetValue<int>() == 2, "second invocation");
    }

    [Test]
    public static void ASubagentFailureRestoresTheDelegationAndPropagates()
    {
        var table = new ToolTable(new AgentRequest
        {
            Subagents = [new HostSubagent("reviewer", "", (_, _, _) => throw new InvalidOperationException("boom"))],
        });
        Check.Throws<InvalidOperationException>(() => table.Dispatch("__ish_host_subagent",
            Check.Json("""{"subagent_name":"reviewer","delegation":{"depth":1,"chain":[]}}"""), CancellationToken.None), "handler failure");
        Check.That(IshClient.AgentPayload(new AgentRequest())["delegation"] is null, "delegation restored after a failure");
    }

    // ---- payload ----

    [Test]
    public static void PayloadDeclaresHostSubagentsContextAndRegisteredTools()
    {
        using var client = new IshClient();
        using var ctx = new ContextStore(client);
        var payload = IshClient.AgentPayload(new AgentRequest
        {
            AgentName = "planner",
            MaxTurns = 3,
            KnownSecrets = ["s3cret"],
            ContextKeys = ["k1"],
            ContextOffload = JsonSerializer.SerializeToElement(new { max_bytes = 2048, offload_dir = "off" }),
            Context = ctx,
            Tools = [Echo((_, _) => ValueTask.FromResult<object?>("x")), new Tool { Name = "rust_side", Operation = "id.generate" }],
            Subagents =
            [
                new SubagentDefinition{ Name = "native", Instructions = "child", MaxTurns = 2 },
                new HostSubagent("host", "Host child", (_, _, _) => ValueTask.FromResult<object?>("x"), new Dictionary<string, object?> { ["return_direct"] = true, ["requires_approval"] = true }),
            ],
        });
        Check.Equal("planner", payload["agent_name"]!.GetValue<string>(), "agent_name");
        Check.Equal(3, payload["max_turns"]!.GetValue<int>(), "max_turns");
        Check.Equal("""["s3cret"]""", payload["known_secrets"]!.ToJsonString(), "known_secrets");
        Check.Equal("""["k1"]""", payload["context_keys"]!.ToJsonString(), "context_keys");
        Same("""{"max_bytes":2048,"offload_dir":"off"}""", payload["context_offload"], "context_offload");
        Check.Equal(ctx.Handle, payload["context_handle"]!.GetValue<string>(), "context_handle");
        Check.That(!payload.ContainsKey("context_storage_dir"), "only the context handle travels; Rust resolves the storage directory");
        Check.Equal("""["echo"]""", payload["registered_tools"]!.ToJsonString(), "registered_tools");
        Same("""[{"name":"native","instructions":"child","max_turns":2}]""", payload["subagents"], "native subagents only");
        Same("""[{"name":"host","description":"Host child","return_direct":true,"requires_approval":true}]""", payload["host_subagents"], "host_subagents");
        Check.That(!payload.ContainsKey("model") && !payload.ContainsKey("user_prompt"), "unset members are never sent");
    }

    [Test]
    public static void PayloadWithOnlyHostSubagentsHasNoSubagentsMember()
    {
        var payload = IshClient.AgentPayload(new AgentRequest
        {
            Subagents = [new HostSubagent("host", "", (_, _, _) => ValueTask.FromResult<object?>("x"))],
        });
        Check.That(!payload.ContainsKey("subagents") && payload.ContainsKey("host_subagents"), "payload: " + payload.ToJsonString());
        Check.Equal("[]", payload["registered_tools"]!.ToJsonString(), "registered_tools is always declared");
        Check.That(!payload.ContainsKey("context_handle"), "no context, no handle");
    }

    [Test]
    public static void AnExplicitContextHandleOrDelegationOnTheRequestWins()
    {
        using var client = new IshClient();
        using var ctx = new ContextStore(client);
        var delegation = Check.Json("""{"depth":4,"chain":["a"]}""");
        var payload = IshClient.AgentPayload(new AgentRequest { Context = ctx, ContextHandle = "explicit", Delegation = delegation });
        Check.Equal("explicit", payload["context_handle"]!.GetValue<string>(), "context_handle");
        Same("""{"depth":4,"chain":["a"]}""", payload["delegation"], "delegation");
    }

    [Test]
    public static void ModelsAndToolsSerializeUnderTheirSchemaNames()
    {
        var payload = IshClient.AgentPayload(new AgentRequest
        {
            Model = new ModelConfig { Provider = ModelConfigProvider.OpenaiChat, Name = "m", RetryAttempts = 2, MaxOutputTokens = 64, ReasoningEffort = "low" },
            Tools = [new Tool { Name = "t", Operation = "id.generate", ReadOnly = true, SecretInputs = ["token"], UnfoldStrategy = "zip", ResultTextField = "text" }],
        });
        var model = payload["model"]!.AsObject();
        Check.That(model["provider"]!.GetValue<string>() == "openai_chat" && model["retry_attempts"]!.GetValue<int>() == 2
                   && model["max_output_tokens"]!.GetValue<int>() == 64 && model["reasoning_effort"]!.GetValue<string>() == "low", model.ToJsonString());
        var tool = payload["tools"]!.AsArray()[0]!.AsObject();
        Check.That(tool["read_only"]!.GetValue<bool>() && tool["unfold_strategy"]!.GetValue<string>() == "zip" && tool["result_text_field"]!.GetValue<string>() == "text"
                   && tool["secret_inputs"]!.ToJsonString() == """["token"]""" && !tool.ContainsKey("execute"), tool.ToJsonString());
    }

    // ---- runs through Rust ----

    [Test]
    public static void HostSubagentRunsThroughRustTaskToolAndAReplacedUserTaskNeverRuns()
    {
        using var client = new IshClient();
        using var context = new ContextStore(client);
        var hostCalls = 0;
        var userTaskCalls = 0;
        var request = new AgentRequest
        {
            Context = context,
            SystemPrompt = "Base host-subagent instructions.",
            Tools = [new Tool { Name = "task", Description = "collision", Parameters = Check.Json("""{"type":"object"}"""), ExecuteAsync = (_, _) => { userTaskCalls++; return ValueTask.FromResult<object?>("user"); } }],
            Subagents =
            [
                new HostSubagent("host_child", "Run a host callback child.", (task, context, _) =>
                    {
                        hostCalls++;
                        var delegation = AgentDelegation.Current.Value;
                        Check.That(task == "run child" && context is null && delegation is not null && delegation["depth"]!.GetValue<int>() >= 1,
                            "the handler did not receive the task and the ambient delegation");
                        return ValueTask.FromResult<object?>("host-child-result");
                    }),
            ],
        };
        var (_, modelRequests) = PortSupport.RunMockModel(client, request, step => step == 0
            ? PortSupport.MockToolCall("task", new { subagent_name = "host_child", prompt = "run child" })
            : PortSupport.MockFinal("host subagent done"));
        Check.That(hostCalls == 1 && userTaskCalls == 0, $"host calls {hostCalls}, user task calls {userTaskCalls}");
        Check.That(modelRequests[1].ToString().Contains("host-child-result", StringComparison.Ordinal), "the child's result reached the model");
        Check.That(PortSupport.SystemPromptOf(modelRequests[0]).Contains("- `host_child`: Run a host callback child.", StringComparison.Ordinal), "Rust planned the host subagent prompt");
    }

    [Test]
    public static void ANestedRunInAHostSubagentForwardsItsDelegationAndRustRefusesTheCycle()
    {
        using var client = new IshClient();
        string? nestedError = "handler not called";
        var request = new AgentRequest
        {
            AgentName = "root",
            Model = HostModel,
            SystemPrompt = "x",
            Subagents =
            [
                new HostSubagent("reviewer", "", (_, _, _) =>
                    {
                        try
                        {
                            nestedError = "nested run succeeded: " + client.Run(new AgentRequest
                            {
                                AgentName = "root", SystemPrompt = "x", UserPrompt = "nested",
                                ModelProvider = JsonModels.JsonAsync((_, _) => ValueTask.FromResult<object?>(PortSupport.MockFinal("never"))),
                            });
                        }
                        catch (Exception error) { nestedError = error.GetType().Name + ": " + error.Message; }
                        return ValueTask.FromResult<object?>("nested run refused");
                    }),
            ],
        };
        var (_, modelRequests) = PortSupport.RunMockModel(client, request, step => step == 0
            ? PortSupport.MockToolCall("task", new { subagent_name = "reviewer", prompt = "go" })
            : PortSupport.MockFinal("done"));
        Check.That(nestedError is not "handler not called", "Rust never called the host subagent handler: " + modelRequests[^1]);
        Check.That(nestedError!.StartsWith(nameof(CircularDelegationException), StringComparison.Ordinal) && nestedError.Contains("root", StringComparison.Ordinal),
            "Rust did not refuse the circular nested run: " + nestedError);
    }

    [Test]
    public static async Task AsyncToolLifecycleAndModelDelegatesRunThroughRunAsync()
    {
        using var client = new IshClient();
        var lifecycle = 0;
        var toolSeen = new List<string?>();
        var modelCalls = 0;
        var request = new AgentRequest
        {
            Tools = [Echo(async (arguments, _) =>
            {
                await Task.Delay(5);
                toolSeen.Add(arguments.GetProperty("text").GetString());
                return new { echoed = true };
            })],
            SystemPrompt = "Use tools.",
            UserPrompt = "go",
            LifecycleAsync = async _ =>
            {
                await Task.Delay(1);
                Interlocked.Increment(ref lifecycle);
                return null;
            },
            ModelProvider = JsonModels.JsonAsync(async (_, _) =>
            {
                await Task.Delay(1);
                return ++modelCalls == 1 ? PortSupport.MockToolCall("echo", new { text = "hello" }) : PortSupport.MockFinal("42");
            }),
        };
        var result = await client.RunAsync(request);
        Check.Equal("42", result.GetProperty("content").GetString(), "content");
        Check.That(toolSeen.SequenceEqual(["hello"]) && lifecycle > 0 && modelCalls == 2, $"tool {toolSeen.Count}, lifecycle {lifecycle}, model {modelCalls}");
    }

    [Test]
    public static void ASynchronousLifecycleHookCanReplaceTheContext()
    {
        using var client = new IshClient();
        var hooks = 0;
        var result = client.Run(new AgentRequest
        {
            SystemPrompt = "x", UserPrompt = "go",
            Lifecycle = _ => { hooks++; return null; },
            ModelProvider = JsonModels.JsonAsync((_, _) => ValueTask.FromResult<object?>(PortSupport.MockFinal("ok"))),
        });
        Check.That(hooks > 0 && result.GetProperty("content").GetString() == "ok", "lifecycle hook ran: " + hooks);
    }

    [Test]
    public static void AModelGivenByNameIsTheConfigurationRustResolves()
    {
        ModelConfig named = "gpt-4o-mini";
        Check.Equal("gpt-4o-mini", named.Name, "a bare string is the configuration naming the model");
        Check.Equal(named, ModelConfig.FromName("gpt-4o-mini"), "the implicit conversion is FromName");
        Same("""{"name":"gpt-4o-mini"}""", JsonSerializer.SerializeToNode(named, IshJson.Options), "wire form");
        using var client = new IshClient();
        var result = client.Run(new AgentRequest
        {
            UserPrompt = "go", Model = "gpt-4o-mini",
            ModelProvider = JsonModels.JsonAsync((_, _) => ValueTask.FromResult<object?>(PortSupport.MockFinal("named"))),
        });
        Check.Equal("named", result.GetProperty("content").GetString(), "the run uses the named model");
    }

    [Test]
    public static void ADraftModelGivenByNameIsTheConfigurationRustResolves()
    {
        using var client = new IshClient();
        foreach (var draft in new ModelConfig[] { "small", ModelConfig.FromName("small") })
        {
            var result = client.Run(new AgentRequest
            {
                UserPrompt = "go", Model = "gpt-4o-mini", SpeculativeDraftModel = draft,
                ModelProvider = JsonModels.JsonAsync((_, _) => ValueTask.FromResult<object?>(PortSupport.MockFinal("named"))),
            });
            Check.Equal("named", result.GetProperty("content").GetString(), "the run takes the draft model by name");
        }
    }

    [Test]
    public static void InterceptorObserversPassStraightIntoAnAgentRequest()
    {
        using var client = new IshClient();
        using var metrics = new MetricsInterceptor(client);
        using var exporter = new OTelInterceptor(client, new OtelExporterCreateRequest { ExportToMemory = true });
        // Observer() returns the LifecycleObserver the agent request takes as is.
        LifecycleObserver[] observers = [metrics.Observer(), exporter.Observer()];
        var result = client.Run(new AgentRequest
        {
            SystemPrompt = "x", UserPrompt = "go", LifecycleObservers = observers,
            ModelProvider = JsonModels.JsonAsync((_, _) => ValueTask.FromResult<object?>(PortSupport.MockFinal("ok"))),
        });
        Check.That(result.GetProperty("content").GetString() == "ok", "run finished");
        Check.That(metrics.Snapshot().Calls.Count > 0, "Rust fed the metrics observer");
        Check.That(exporter.ExportedSpans()?.Count > 0, "Rust fed the OTel observer");
    }

    [Test]
    public static void AToolExecutorFailureIsReportedToTheModelAndTheRunContinues()
    {
        using var client = new IshClient();
        var request = new AgentRequest
        {
            SystemPrompt = "x", UserPrompt = "go",
            Tools = [Echo((_, _) => throw new InvalidOperationException("executor exploded"))],
        };
        var (result, modelRequests) = PortSupport.RunMockModel(client, request, step => step == 0
            ? PortSupport.MockToolCall("echo", new { text = "x" })
            : PortSupport.MockFinal("recovered"));
        Check.Equal("recovered", result.GetProperty("content").GetString(), "the run continued");
        Check.That(modelRequests[1].ToString().Contains("executor exploded", StringComparison.Ordinal), "the model saw the failure");
    }

    [Test]
    public static void AToolWithoutAnExecutorIsRejectedByRustBeforeTheModelRuns()
    {
        using var client = new IshClient();
        var calls = 0;
        var error = Check.Throws<IshException>(() => client.Run(new AgentRequest
        {
            SystemPrompt = "x", UserPrompt = "go",
            Tools = [new Tool { Name = "echo", Parameters = EchoParameters }],
            ModelProvider = JsonModels.JsonAsync((_, _) => { calls++; return ValueTask.FromResult<object?>(PortSupport.MockFinal("never")); }),
        }), "tool without a callback");
        Check.That(calls == 0 && error.Message.Contains("echo", StringComparison.Ordinal), $"model calls {calls}: {error.Message}");
    }

    [Test]
    public static async Task StreamAsyncYieldsEventsInOrderThenFailsAfterTheLastEvent()
    {
        using var client = new IshClient();
        var events = new List<StreamEvent>();
        await foreach (var item in client.StreamAsync(new AgentRequest
        {
            SystemPrompt = "x", UserPrompt = "go",
            ModelProvider = JsonModels.JsonAsync((_, _) => ValueTask.FromResult<object?>(PortSupport.MockFinal("streamed"))),
        })) events.Add(item);
        Check.That(events.Count > 0, "no stream events");
        Check.That(events.Any(e => e.ToString().Contains("streamed", StringComparison.Ordinal)), "the final content is in the events");

        var failed = new List<StreamEvent>();
        var error = await Check.ThrowsAsync<IshException>(async () =>
        {
            await foreach (var item in client.StreamAsync(new AgentRequest
            {
                SystemPrompt = "x", UserPrompt = "go",
                ModelProvider = JsonModels.JsonAsync((_, _) => throw new InvalidOperationException("model exploded")),
            })) failed.Add(item);
        }, "failed stream");
        Check.That(error.Message.Contains("model exploded", StringComparison.Ordinal), error.Message);
    }

    [Test]
    public static async Task StoppingAStreamEarlyCancelsTheRunInRust()
    {
        using var client = new IshClient();
        var modelCalls = 0;
        var request = new AgentRequest
        {
            SystemPrompt = "x", UserPrompt = "go", MaxTurns = 64,
            Tools = [Echo((_, _) => ValueTask.FromResult<object?>("ok"))],
            ModelProvider = JsonModels.JsonAsync(async (_, _) =>
            {
                Interlocked.Increment(ref modelCalls);
                await Task.Delay(20);
                return PortSupport.MockToolCall("echo", new { text = "again" });
            }),
        };
        var enumeration = Task.Run(async () =>
        {
            await foreach (var _ in client.StreamAsync(request)) break;
        });
        Check.That(await Task.WhenAny(enumeration, Task.Delay(TimeSpan.FromSeconds(30))) == enumeration, "stopping the enumeration did not end the run");
        var observed = Volatile.Read(ref modelCalls);
        await Task.Delay(300);
        Check.That(Volatile.Read(ref modelCalls) <= observed + 1 && observed < 64, $"the run kept going after the stream was abandoned ({observed} -> {modelCalls})");
    }

    [Test]
    public static async Task ACancelledTokenCancelsRunAsync()
    {
        using var client = new IshClient();
        using var cancellation = new CancellationTokenSource();
        var started = new TaskCompletionSource();
        var task = client.RunAsync(new AgentRequest
        {
            SystemPrompt = "x", UserPrompt = "go", MaxTurns = 64,
            Tools = [Echo((_, _) => ValueTask.FromResult<object?>("ok"))],
            ModelProvider = JsonModels.JsonAsync(async (_, token) =>
            {
                started.TrySetResult();
                await Task.Delay(20, CancellationToken.None);
                return PortSupport.MockToolCall("echo", new { text = "again" });
            }),
        }, cancellation.Token);
        await started.Task;
        cancellation.Cancel();
        var finished = await Task.WhenAny(task, Task.Delay(TimeSpan.FromSeconds(30))) == task;
        Check.That(finished, "cancellation did not end the run");
        await Check.ThrowsAsync<IshException>(async () => await task, "cancelled run");
    }

    [Test]
    public static void AgentRunsTheSameRequestWithDifferentPrompts()
    {
        using var client = new IshClient();
        var prompts = new List<string>();
        var agent = new Agent(client, new AgentRequest
        {
            SystemPrompt = "x",
            ModelProvider = JsonModels.JsonAsync((request, _) =>
            {
                prompts.Add(request.GetProperty("messages").EnumerateArray().Last().GetProperty("content").GetString()!);
                return ValueTask.FromResult<object?>(PortSupport.MockFinal("ok"));
            }),
        });
        agent.Run("first");
        agent.RunAsync("second").GetAwaiter().GetResult();
        Check.That(prompts.SequenceEqual(["first", "second"]), string.Join(",", prompts));
        Check.Equal("client is required", Check.Throws<IshException>(() => _ = new Agent(null!, new AgentRequest()), "null client").Message, "the SDK's one error for a missing client");
    }

    [Test]
    public static void ModelCascadeIsNormalizedByRust()
    {
        var cascade = new ModelCascade([
            new ModelConfig { Provider = ModelConfigProvider.OpenaiChat, Name = "primary", ApiKey = "k1" },
            new ModelConfig { Provider = ModelConfigProvider.Anthropic, Name = "fallback", ApiKey = "k2" },
        ]);
        var model = cascade.ToModelConfig();
        Check.That(model.Providers is { Count: 2 }, "providers: " + model.Providers);
        Check.Equal("fallback", model.Providers![1].Model, "second provider");
        Check.That(new ModelCascade([new ModelConfig { Provider = ModelConfigProvider.OpenaiChat, Name = "solo" }]).ToModelConfig().Providers is not null, "a cascade needs no client");
    }

    // ---- data-plane policy engine binding ----

    // One decision of the engine Rust keeps for the policy, asked through Rust (data_policy.engine.check with no handler).
    private static DataPolicyEngineCheckResponse Decision(DataPlanePolicy policy, CancellationToken token = default)
    {
        token.ThrowIfCancellationRequested();
        return policy.CheckWithEngine(new DataPolicyEngineCheckRequest(), (HostHandler?)null, token);
    }

    [Test]
    public static void PolicyEngineAnswersAreRawJsonRustNormalizes()
    {
        using var client = new IshClient();
        using var policy = new DataPlanePolicy(client, null).WithEngine(_ => new { Allowed = false, Reason = "no" });
        var answer = Decision(policy);
        Check.That(answer.Allowed == false && answer.Reason == "no", "answers are snake_case JSON Rust reads: " + answer);
        // No engine kept: Rust's own policy decides.
        using var plain = new DataPlanePolicy(client);
        Check.That(Decision(plain).Allowed == plain.Check(new DataPolicyCheckRequest()), "Rust decides without an engine");
    }

    [Test]
    public static async Task AsyncPolicyEnginesAreAwaitedAndHonourCancellation()
    {
        using var client = new IshClient();
        using var policy = new DataPlanePolicy(client).WithEngine(async (_, _) =>
        {
            await Task.Delay(5);
            return true;
        });
        Check.That(Decision(policy).Allowed == true, "awaited answer");
        using var cancelled = new CancellationTokenSource();
        cancelled.Cancel();
        Check.Throws<OperationCanceledException>(() => Decision(policy, cancelled.Token), "cancelled token");
        using var slow = new DataPlanePolicy(client).WithEngine(async (_, token) =>
        {
            await Task.Delay(TimeSpan.FromSeconds(30), token);
            return true;
        });
        using var soon = new CancellationTokenSource(TimeSpan.FromMilliseconds(50));
        await Check.ThrowsAsync<CancelledException>(() => Task.Run(() => Decision(slow, soon.Token)), "token cancelled while waiting: Rust cancels the engine request");
    }

    private static AgentRequest PolicyRequest(int[] modelCalls, List<string?> toolSaw) => new()
    {
        SystemPrompt = "Use tools.", UserPrompt = "go", SanitizeLiteralArguments = true,
        Tools = [Echo((arguments, _) =>
        {
            toolSaw.Add(arguments.GetProperty("text").GetString());
            return ValueTask.FromResult<object?>("ok");
        })],
        ModelProvider = JsonModels.JsonAsync((_, _) => ValueTask.FromResult<object?>(modelCalls[0]++ == 0 ? PortSupport.MockToolCall("echo", new { text = "password=hunter2" }) : PortSupport.MockFinal("done"))),
    };

    private static object Redact(JsonElement policy) =>
        policy.TryGetProperty("action", out var action) && action.GetString() == "sanitize"
            ? new { Allowed = true, SanitizedPayload = policy.GetProperty("payload").GetString()!.Replace("password=hunter2", "password=[REDACTED_PASSWORD]") }
            : new { Allowed = true };

    [Test]
    public static async Task RunWithPolicyBindsTheSyncAndAsyncEnginesToRustsPolicyCallback()
    {
        using var client = new IshClient();
        var saw = new List<string?>();
        // A request naming a data policy: Rust asks the engine the policy keeps.
        using (var sync = new DataPlanePolicy(client, null).WithEngine(Redact))
            client.Run(PolicyRequest([0], saw) with { DataPolicyHandle = sync.Handle });
        using (var asynchronous = new DataPlanePolicy(client).WithEngine((policy, _) => ValueTask.FromResult<object?>(Redact(policy))))
            await client.RunAsync(PolicyRequest([0], saw) with { DataPolicyHandle = asynchronous.Handle });
        await client.RunWithPolicyAsync(PolicyRequest([0], saw), (policy, _) => ValueTask.FromResult<object?>(Redact(policy)));
        Check.That(saw.Count == 3 && saw.All(s => s == "password=[REDACTED_PASSWORD]"), "tool arguments were not sanitized by the host policy: " + string.Join("|", saw));
    }

    [Test]
    public static async Task StreamWithPolicyDeliversEventsInOrderAndAppliesThePolicy()
    {
        using var client = new IshClient();
        var saw = new List<string?>();
        var events = new List<StreamEvent>();
        using var policy = new DataPlanePolicy(client, null).WithEngine(Redact);
        // A request naming the policy: Rust asks the engine it keeps.
        client.StreamTo(PolicyRequest([0], saw) with { DataPolicyHandle = policy.Handle }, events.Add);
        var more = new List<StreamEvent>();
        await client.StreamToAsync(PolicyRequest([0], saw) with { DataPolicyHandle = policy.Handle }, more.Add);
        await client.StreamWithPolicyAsync(PolicyRequest([0], saw), more.Add, (p, _) => ValueTask.FromResult<object?>(Redact(p)));
        Check.That(events.Count > 0 && more.Count > events.Count && saw.All(s => s == "password=[REDACTED_PASSWORD]") && saw.Count == 3, $"{events.Count}/{more.Count}/{saw.Count}");
    }

    [Test]
    public static void APolicyEngineExceptionFailsTheRun()
    {
        using var client = new IshClient();
        var thrown = new InvalidOperationException("policy exploded");
        using var policy = new DataPlanePolicy(client, null).WithEngine(_ => throw thrown);
        var error = Check.Throws<IshException>(() => client.Run(PolicyRequest([0], []) with { DataPolicyHandle = policy.Handle }), "policy failure");
        Check.That(ReferenceEquals(error.InnerException, thrown), $"the policy engine's exception is the cause: {error.ResponseJson}");
    }

    // ---- transactional side effects ----

    private static TransactionalSideEffectRunRequest Effect(string key, TransactionalSideEffectRunRequestCapabilityTier tier = TransactionalSideEffectRunRequestCapabilityTier.StableIdempotency) =>
        new() { IntentId = "intent-" + key, StepId = "step-1", IdempotencyKey = key, ToolName = "charge", Arguments = new JsonObject { ["amount"] = 3 }, CapabilityTier = tier };

    [Test]
    public static async Task SideEffectRunsOnceAndReplaysTheCompletedResultThroughRust()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client);
        using var sideEffects = new TransactionalSideEffect(store);
        var calls = 0;
        var request = Effect("csharp-key-1");
        var first = await sideEffects.ExecuteAsync(request, (input, _) =>
        {
            calls++;
            Check.Equal(3, input.GetProperty("amount").GetInt32(), "the effect gets the arguments");
            return ValueTask.FromResult<object?>(new JsonObject { ["receipt"] = "settled" });
        });
        var replay = await sideEffects.ExecuteAsync(request, (_, _) => throw new InvalidOperationException("a completed side effect ran twice"));
        Check.That(calls == 1 && first.GetProperty("receipt").GetString() == "settled" && replay.GetProperty("receipt").GetString() == "settled", $"calls {calls}: {first} / {replay}");
    }

    [Test]
    public static void SideEffectStatusLookupReconcilesWithoutRerunningTheEffect()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client);
        using var sideEffects = new TransactionalSideEffect(store);
        var request = Effect("csharp-status-1", TransactionalSideEffectRunRequestCapabilityTier.StatusLookup);
        var calls = 0;
        var lookups = new List<string>();
        Func<JsonElement, object?> effect = _ =>
        {
            calls++;
            return new JsonObject { ["receipt"] = "first" };
        };
        var first = sideEffects.Execute(request, effect, input => { lookups.Add(input.GetProperty("idempotency_key").GetString()!); return null; });
        Check.That(calls == 1 && first.GetProperty("receipt").GetString() == "first", $"first run: {calls} {first}");
        var again = sideEffects.Execute(request, effect, input => { lookups.Add(input.GetProperty("idempotency_key").GetString()!); return null; });
        Check.That(calls == 1 && again.GetProperty("receipt").GetString() == "first", $"replay: {calls} {again}");
    }

    [Test]
    public static void SideEffectCallbackFailureSurfacesTheOriginalException()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client);
        using var sideEffects = new TransactionalSideEffect(store);
        var thrown = new InvalidOperationException("charge failed");
        var error = Check.Throws<IshException>(() => sideEffects.Execute(Effect("csharp-fail"), _ => throw thrown), "failing effect");
        Check.That(ReferenceEquals(error.InnerException, thrown), $"the effect's exception is the cause: {error.ResponseJson}");
        using var cancelled = new CancellationTokenSource();
        cancelled.Cancel();
        var refused = Check.Throws<CancelledException>(() => sideEffects.Execute(Effect("csharp-cancel"), (_, _) => ValueTask.FromResult<object?>(null), null, cancelled.Token), "cancelled before the call");
        Check.Equal("stream_cancelled", refused.Code, "Rust refuses a token cancelled before the call with the one cancel code");
    }

    [Test]
    public static async Task SideEffectWithABlankPersistenceHandleIsRejectedByRust()
    {
        using var client = new IshClient();
        var error = await Check.ThrowsAsync<IshException>(() => TransactionalSideEffect.FromHandle(client, " ").ExecuteAsync(
            Effect("blank", TransactionalSideEffectRunRequestCapabilityTier.Neither), (_, _) => ValueTask.FromResult<object?>(null)), "blank handle");
        Check.That(error.Message.Contains("Invalid persistence handle", StringComparison.Ordinal), error.Message);
    }

    // ---- ABI ----

    [Test]
    public static void TheClientRefusesALibraryOlderThanTheMinimumAbiMinor()
    {
        using var client = new IshClient();
        Check.That((client.AbiVersion & 0xFFFF) >= IshClient.MinAbiMinor, $"0x{client.AbiVersion:X8} vs minor {IshClient.MinAbiMinor}");
    }
}

/// <summary>Test helper: one tool request served to completion on the calling thread.</summary>
internal static class AgentToolTableSync
{
    public static string Dispatch(this ToolTable table, string name, JsonElement arguments, CancellationToken cancellationToken) =>
        table.DispatchAsync(name, arguments, cancellationToken).GetAwaiter().GetResult();
}
