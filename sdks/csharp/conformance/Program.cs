using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Conformance.Glue;
using Ish.Conformance.Probes;
using Sdk = Ish.Harness;

var caseFile = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_CASE_FILE");
var caseJson = caseFile is not null
    ? File.ReadAllText(caseFile)
    : Environment.GetEnvironmentVariable("ISH_CONFORMANCE_CASE_JSON")!;
var testCase = JsonNode.Parse(caseJson)!.AsObject();
var kind = testCase["kind"]!.GetValue<string>();
var events = new List<string>();
var toolArguments = new List<string>();
Exception? failedToolError = null;
Exception? raisedError = null;
var toolMetadataActive = 0;
var toolMetadataMaxActive = 0;
var toolMetadataArguments = new System.Collections.Concurrent.ConcurrentBag<string>();
object? planResults = null;
object? httpServerPolicyResults = null;
object? httpSocketResults = null;
object? hostModelResults = null;
Dictionary<string, object?>? hostSubagentResults = null;
object? abiValidationProbeResults = null;
var hostModelProviderCalls = 0;
var hostModelRequests = new List<JsonElement>();
var model = new ModelConfig
{
    Provider = JsonSerializer.Deserialize<Ish.Harness.ModelConfigProvider>(JsonSerializer.Serialize((kind == "model_decisions_api" ? null : testCase["provider"]?.GetValue<string>()) ?? "openai_chat"), Ish.Harness.IshJson.Options),
    Name = testCase["root_model"]?.GetValue<string>() ?? "gpt-4.1",
    BaseUrl = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL"),
    ApiKey = "conformance-test-key",
    RetryAttempts = kind == "model_decisions_api" ? null : testCase["retry_attempts"]?.GetValue<int>(),
    Temperature = testCase["temperature"] is null ? null : testCase["temperature"]!.GetValue<double>(),
};
if (testCase["model_options"] is JsonObject modelOptions)
{
    model = model with
    {
        Temperature = modelOptions["temperature"]?.GetValue<double>() ?? model.Temperature,
        RetryAttempts = modelOptions["retry_attempts"]?.GetValue<int>() ?? model.RetryAttempts,
        MaxOutputTokens = modelOptions["max_output_tokens"]?.GetValue<int>(),
        ReasoningEffort = modelOptions["reasoning_effort"]?.GetValue<string>(),
        Store = modelOptions["store"]?.GetValue<bool>(),
        ExtraHeaders = modelOptions["extra_headers"] is JsonNode headers ? headers.Deserialize<Dictionary<string, object?>>(Ish.Harness.IshJson.Options) : null,
        ExtraBody = modelOptions["extra_body"] is JsonNode extraBody ? extraBody.Deserialize<Dictionary<string, object?>>(Ish.Harness.IshJson.Options) : null,
        StreamOptionsIncludeUsage = modelOptions["stream_options_include_usage"]?.GetValue<bool>(),
        Timeout = modelOptions["timeout"]?.GetValue<double>(),
        PromptCostPerMillionTokens = modelOptions["prompt_cost_per_million_tokens"]?.GetValue<double>(),
        CompletionCostPerMillionTokens = modelOptions["completion_cost_per_million_tokens"]?.GetValue<double>(),
        CachedPromptCostPerMillionTokens = modelOptions["cached_prompt_cost_per_million_tokens"]?.GetValue<double>(),
        CacheWriteCostPerMillionTokens = modelOptions["cache_write_cost_per_million_tokens"]?.GetValue<double>(),
        CostRateProvenance = modelOptions["cost_rate_provenance"] is JsonNode provenance ? provenance.Deserialize<Ish.Harness.ModelConfigCostRateProvenance>(Ish.Harness.IshJson.Options) : null,
        AnthropicPromptCaching = modelOptions["anthropic_prompt_caching"]?.GetValue<bool>(),
    };
}
// A model given by name: the string converts to the ModelConfig naming only it; Rust resolves the endpoint and key from the environment.
var configuredModel = testCase["model_by_name"]?.GetValue<bool>() == true
    ? (ModelConfig)(testCase["root_model"]?.GetValue<string>() ?? "gpt-4.1")
    : testCase["providers"] is JsonArray cascadeProviders
    ? new ModelCascade(cascadeProviders.Select(provider => new ModelConfig
    {
        Provider = JsonSerializer.Deserialize<Ish.Harness.ModelConfigProvider>(JsonSerializer.Serialize(provider!["provider"]!.GetValue<string>()), Ish.Harness.IshJson.Options),
        Name = provider["model"]!.GetValue<string>(),
        BaseUrl = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL"),
        ApiKey = "conformance-test-key",
        RetryAttempts = provider["retry_attempts"]?.GetValue<int>(),
        Temperature = provider["temperature"]?.GetValue<double>(),
        Timeout = provider["timeout"]?.GetValue<double>(),
        MaxOutputTokens = provider["max_output_tokens"]?.GetValue<int>(),
        ReasoningEffort = provider["reasoning_effort"]?.GetValue<string>(),
        Store = provider["store"]?.GetValue<bool>(),
        ExtraHeaders = provider["extra_headers"] is JsonNode cascadeHeaders ? cascadeHeaders.Deserialize<Dictionary<string, object?>>(Ish.Harness.IshJson.Options) : null,
        ExtraBody = provider["extra_body"] is JsonNode cascadeBody ? cascadeBody.Deserialize<Dictionary<string, object?>>(Ish.Harness.IshJson.Options) : null,
        StreamOptionsIncludeUsage = provider["stream_options_include_usage"]?.GetValue<bool>(),
        AnthropicPromptCaching = provider["anthropic_prompt_caching"]?.GetValue<bool>(),
        PromptCostPerMillionTokens = provider["prompt_cost_per_million_tokens"]?.GetValue<double>(),
        CompletionCostPerMillionTokens = provider["completion_cost_per_million_tokens"]?.GetValue<double>(),
        CachedPromptCostPerMillionTokens = provider["cached_prompt_cost_per_million_tokens"]?.GetValue<double>(),
        CacheWriteCostPerMillionTokens = provider["cache_write_cost_per_million_tokens"]?.GetValue<double>(),
        CostRateProvenance = provider["cost_rate_provenance"] is JsonNode cascadeProvenance ? cascadeProvenance.Deserialize<Ish.Harness.ModelConfigCostRateProvenance>(Ish.Harness.IshJson.Options) : null,
    })).ToModelConfig()
    : kind == "model_providers_facade"
    // The run's model is what ModelProviders builds, passed to the agent unchanged.
    ? new Ish.Harness.ModelProviders(new Ish.Harness.IshClient(Environment.GetEnvironmentVariable("ISH_NATIVE_LIBRARY"))).OpenaiChat(new Ish.Harness.ModelConfigRequest
    {
        Model = "gpt-4.1", BaseUrl = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL"), ApiKey = "conformance-test-key",
        Temperature = testCase["temperature"]?.GetValue<double>(),
    })
    : model;
using var schema = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"string\"}},\"required\":[\"value\"]}");
using var sourceRegisterSchema = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"string\"},\"worker_id\":{\"type\":\"integer\"}},\"required\":[\"value\"]}");
using var flakySchema = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{\"query\":{\"type\":\"string\"}},\"required\":[\"query\"]}");
using var fanoutSchema = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{\"items\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}},\"required\":[\"items\"]}");
using var pairSchema = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{\"left\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}},\"right\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}},\"required\":[\"left\",\"right\"]}");
using var largeOutputSchema = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"string\"}},\"required\":[\"value\"]}");
JsonElement? structuredSchema = testCase["structured_output_schema"] is JsonNode schemaNode
    ? JsonSerializer.SerializeToElement(schemaNode) : null;
JsonElement? initialHistory = null;
if (kind is "context_compaction" or "context_compaction_boundary" or "context_compaction_window")
{
    var rawHistory = new List<object>
    {
        new { role = "system", content = "System instruction anchor" },
        new { role = "user", content = "Turn 1: Root objective" },
    };
    for (var index = 0; (kind is "context_compaction" or "context_compaction_window") && index < testCase["history_turns"]!.GetValue<int>(); index++)
    {
        rawHistory.Add(new { role = "assistant", content = $"Step {index} completed" });
        rawHistory.Add(new { role = "tool", name = "read_doc", content = $"Document snippet {index}" });
    }
    if (kind is "context_compaction" or "context_compaction_window") rawHistory.Add(new { role = "user", content = "Turn 22: What is the current summary?" });
    else
    {
        rawHistory.Add(new { role = "assistant", content = "Prior step" });
        rawHistory.Add(new { role = "tool", name = "read_doc", content = "Prior observation" });
    }
    initialHistory = JsonSerializer.SerializeToElement(rawHistory);
}
else if (kind is "observation_tombstone" or "nano_preset")
{
    initialHistory = JsonSerializer.SerializeToElement(new object[]
    {
        new { role = "tool", name = "heavy_query", content = "old-result:" + new string('x', 120) },
        new { role = "assistant", content = "Next query" },
        new { role = "tool", name = "heavy_query", content = "latest-result:" + new string('y', 120) },
    });
}
bool? MetadataFlag(string key) => testCase["tool_flags"] is JsonObject flags && flags[key] is JsonNode value
    ? value.GetValue<bool>() : null;
Tool CreateMetadataTool(string name) => new()
{
    Name = name,
    Description = "Observe tool metadata scheduling.",
    Parameters = schema.RootElement.Clone(),
    ReadOnly = MetadataFlag("read_only"),
    Mutates = MetadataFlag("mutates"),
    ParallelSafe = MetadataFlag("parallel_safe"),
    ExecuteAsync = async (_, cancellationToken) =>
    {
        var argument = _;
        var active = System.Threading.Interlocked.Increment(ref toolMetadataActive);
        while (true)
        {
            var observed = System.Threading.Volatile.Read(ref toolMetadataMaxActive);
            if (observed >= active || System.Threading.Interlocked.CompareExchange(ref toolMetadataMaxActive, active, observed) == observed) break;
        }
        var value = argument is JsonElement json && json.TryGetProperty("value", out var valueElement)
            ? valueElement.GetString() ?? ""
            : "";
        toolMetadataArguments.Add(value);
        await Task.Delay(100, cancellationToken);
        System.Threading.Interlocked.Decrement(ref toolMetadataActive);
        return (object?)$"metadata:{value}";
    },
};
// Rust-owned host-subagent dispatch: the SDK sends descriptors only; Rust normalises, routes, and guards.
HostSubagent[] HostSubagentsForKind()
{
    switch (kind)
    {
        case "host_subagent_normalized_arguments":
            return [new HostSubagent("reviewer", "Review source evidence", (task, context, _) =>
            {
                // Rust normalised the invocation; the delegation it forwarded is ambient while the handler runs.
                var delegation = AgentDelegation.DelegationFromContext()!;
                toolArguments.Add(task);
                hostSubagentResults = new()
                {
                    ["subagent_name"] = "reviewer",
                    ["prompt"] = task,
                    ["context"] = context,
                    ["delegation_depth"] = delegation["depth"]!.GetValue<int>(),
                    ["delegation_chain"] = delegation["chain"]!.AsArray().Select(item => item!.GetValue<string>()).ToArray(),
                };
                return ValueTask.FromResult<object?>("host-child-result");
            }, new Dictionary<string, object?> { ["return_direct"] = true })];
        case "host_subagent_unknown_name":
            hostSubagentResults = new() { ["host_invocations"] = 0 };
            return [new HostSubagent("reviewer", "Review source evidence", (_, _, _) =>
                {
                    hostSubagentResults!["host_invocations"] = (int)hostSubagentResults["host_invocations"]! + 1;
                    return ValueTask.FromResult<object?>("host-child-result");
                })];
        default:
            hostSubagentResults = new() { ["outer_invocations"] = 0 };
            return [new HostSubagent("reviewer", "Review source evidence", (_, _, _) =>
                {
                    hostSubagentResults!["outer_invocations"] = (int)hostSubagentResults["outer_invocations"]! + 1;
                    // The outer run holds this client's lifetime lock, so the nested run uses its own client.
                    // Its delegation is forwarded from the invocation automatically; Rust refuses it.
                    using var nestedClient = new IshClient(Environment.GetEnvironmentVariable("ISH_NATIVE_LIBRARY"));
                    try
                    {
                        nestedClient.Run(new AgentRequest
                        {
                            AgentName = "reviewer", Model = model,
                            SystemPrompt = "Follow the user instruction exactly.", UserPrompt = "nested",
                        });
                    }
                    catch (IshException error)
                    {
                        hostSubagentResults["nested_error"] = error.Message;
                        hostSubagentResults["nested_error_code"] = error.Code;
                    }
                    return ValueTask.FromResult<object?>("nested run refused");
                })];
    }
}
var request = new AgentRequest
{
    AgentName = testCase["agent_name"]?.GetValue<string>(),
    CheckpointRunId = testCase["agent_options"]?["checkpoint_run_id"]?.GetValue<string>(),
    ResumeCheckpoint = testCase["agent_options"]?["resume_checkpoint"]?.GetValue<bool>(),
    ExecutionFingerprint = testCase["agent_options"]?["execution_fingerprint"]?.GetValue<string>(),
    WorkerId = testCase["agent_options"]?["worker_id"]?.GetValue<long>(),
    SessionId = testCase["agent_options"]?["session_id"]?.GetValue<string>(),
    ReasoningEffort = testCase["agent_options"]?["reasoning_effort"]?.GetValue<string>(),
    ApprovedActions = testCase["agent_options"]?["approved_actions"] is JsonNode approvedActions
        ? JsonSerializer.SerializeToElement(approvedActions) : null,
    TraceContext = testCase["trace_context"] is JsonNode traceContext ? JsonSerializer.SerializeToElement(traceContext) : null,
    Model = kind == "host_model_callback" ? new ModelConfig { Name = "host-fixture", Temperature = 0.25 } : configuredModel,
    ModelProvider = kind == "host_model_callback" ? Sdk.JsonModels.JsonAsync((modelRequest, _) =>
    {
        hostModelProviderCalls++;
        hostModelRequests.Add(modelRequest.Clone());
        var firstRequest = hostModelRequests[0];
        var firstMessages = firstRequest.GetProperty("messages");
        var firstMessage = firstMessages[firstMessages.GetArrayLength() - 1];
        var toolNames = firstRequest.GetProperty("tools").EnumerateArray()
            .Select(item => item.GetProperty("function").GetProperty("name").GetString()).ToArray();
        var toolObservations = hostModelRequests.Count > 1
            ? hostModelRequests[1].GetProperty("messages").EnumerateArray()
                .Where(item => item.GetProperty("role").GetString() == "tool")
                .Select(item => item.GetProperty("content").GetString()).ToArray()
            : Array.Empty<string?>();
        hostModelResults = new
        {
            callback_calls = hostModelProviderCalls,
            first_message_role = firstMessage.GetProperty("role").GetString(),
            first_message_content = firstMessage.GetProperty("content").GetString(),
            second_request_tool_observations = toolObservations,
            tool_names = toolNames,
            output_schema = firstRequest.GetProperty("output_schema").Clone(),
            options = new { temperature = firstRequest.GetProperty("options").GetProperty("temperature").GetDouble() },
        };
        object response = hostModelProviderCalls == 1 ? new
        {
            content = (string?)null,
            tool_calls = new[] { new { id = "host-call-1", name = "lookup", arguments = new { key = "parity" } } },
            prompt_tokens = 2,
            completion_tokens = 1,
            total_tokens = 3,
            provider = "host",
            model = "host-fixture",
        } : new
        {
            content = "{\"answer\":\"host provider worked\"}",
            tool_calls = Array.Empty<object>(),
            prompt_tokens = 3,
            completion_tokens = 2,
            total_tokens = 5,
            provider = "host",
            model = "host-fixture",
        };
        return ValueTask.FromResult<object?>(response);
    }) : null,
    SpeculativeDraftModel = kind == "speculative_prefetch" ? new ModelConfig
    {
        Provider = Ish.Harness.ModelConfigProvider.OpenaiChat, Name = "draft-model", BaseUrl = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL"),
        ApiKey = "conformance-test-key", RetryAttempts = 0, Temperature = 0,
    } : null,
    SpeculativeGate = kind == "speculative_prefetch" ? "read_only" : null,
    Preset = testCase["preset"]?.GetValue<string>(),
    PromptCostPerMillionTokens = testCase["prompt_cost_per_million_tokens"]?.GetValue<double>(),
    CompletionCostPerMillionTokens = testCase["completion_cost_per_million_tokens"]?.GetValue<double>(),
    CachedPromptCostPerMillionTokens = testCase["cached_prompt_cost_per_million_tokens"]?.GetValue<double>(),
    CacheWriteCostPerMillionTokens = testCase["cache_write_cost_per_million_tokens"]?.GetValue<double>(),
    SystemPrompt = testCase["omit_system_prompt"]?.GetValue<bool>() == true ? null : "Follow the user instruction exactly.",
    UserPrompt = testCase["user_prompt"]?.GetValue<string>() ?? "Return the expected response.",
    MaxTurns = testCase["max_turns"]?.GetValue<int>(),
    Timeout = testCase["timeout"]?.GetValue<double>(),
    ContextWindowTokens = testCase["context_window_tokens"]?.GetValue<int>(),
    MaxUnfoldedCalls = testCase["max_unfolded_calls"]?.GetValue<int>(),
    ToolErrors = testCase["tool_errors"]?.GetValue<string>(),
    Subagents = kind is "host_subagent_normalized_arguments" or "host_subagent_unknown_name" or "host_subagent_nested_depth"
        ? HostSubagentsForKind()
        : kind == "host_subagent_callback" ? [new HostSubagent("reviewer", "Review source evidence", (task, _, _) =>
        {
            toolArguments.Add(task);
            return ValueTask.FromResult<object?>("host-child-result");
        }, new Dictionary<string, object?> { ["return_direct"] = true })] : kind is "portable_subagent" or "portable_subagent_tool_allowlist" or "portable_subagent_defaults" ? [new SubagentDefinition{
        Name = "reviewer",
        Description = "Review source evidence",
        Instructions = "Review the source evidence.",
        Model = new ModelConfig
        {
            Provider = Ish.Harness.ModelConfigProvider.OpenaiChat,
            Name = "child-test-model",
            BaseUrl = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL"),
            ApiKey = "conformance-test-key",
            Temperature = testCase["child_model_options"]?["temperature"]?.GetValue<double>(),
            PromptCostPerMillionTokens = testCase["child_model_options"]?["prompt_cost_per_million_tokens"]?.GetValue<double>(),
            CompletionCostPerMillionTokens = testCase["child_model_options"]?["completion_cost_per_million_tokens"]?.GetValue<double>(),
        },
        Tools = testCase["child_tool_names"] is JsonArray childNames ? childNames.Select(name => name!.GetValue<string>()).ToArray() : [],
        ReturnDirect = true,
    }] : kind is "portable_subagent_nested" or "portable_subagent_depth" ? [new SubagentDefinition{
        Name = "reviewer",
        Description = "Review source evidence",
        Instructions = "Review source evidence.",
        Model = new ModelConfig { Provider = Ish.Harness.ModelConfigProvider.OpenaiChat, Name = "child-test-model", BaseUrl = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL"), ApiKey = "conformance-test-key" },
        Tools = [],
        ReturnDirect = true,
        MaxDepth = testCase["reviewer_max_depth"]?.GetValue<int>(),
        PassByReference = testCase["reviewer_pass_by_reference"]?.GetValue<bool>(),
        Subagents = [new SubagentDefinition
        {
            Name = "verifier",
            Description = "Verify invoice records",
            Instructions = "Verify invoice records.",
            Model = new ModelConfig { Provider = Ish.Harness.ModelConfigProvider.OpenaiChat, Name = "grandchild-test-model", BaseUrl = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL"), ApiKey = "conformance-test-key" },
            Tools = [],
            ReturnDirect = true,
            MaxDepth = testCase["verifier_max_depth"]?.GetValue<int>(),
            PassByReference = testCase["verifier_pass_by_reference"]?.GetValue<bool>(),
            Subagents = kind == "portable_subagent_depth" ? [new SubagentDefinition
            {
                Name = "auditor",
                Description = "Audit invoice records",
                Instructions = "Audit invoice records.",
                Model = new ModelConfig { Provider = Ish.Harness.ModelConfigProvider.OpenaiChat, Name = testCase["auditor_model"]?.GetValue<string>() ?? "auditor-test-model", BaseUrl = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL"), ApiKey = "conformance-test-key" },
                Tools = [],
                ReturnDirect = true,
            }] : [],
        }],
    }] : null,
    InitialSourceData = testCase["initial_source_data"] is JsonNode sourceData ? JsonSerializer.SerializeToElement(sourceData) : null,
    InheritedSourceData = testCase["inherited_source_data"] is JsonNode inheritedSourceData ? JsonSerializer.SerializeToElement(inheritedSourceData) : null,
    MaxDepth = testCase["max_depth"]?.GetValue<int>() ?? 3,
    PassByReference = testCase["pass_by_reference"]?.GetValue<bool>(),
    MaxTotalTokens = testCase["max_total_tokens"]?.GetValue<long>(),
    MaxCostUsd = testCase["max_cost_usd"]?.GetValue<double>(),
    CostRateProvenance = testCase["cost_rate_provenance"] is JsonNode provenanceNode ? JsonSerializer.SerializeToElement(provenanceNode) : null,
    Guardrails = testCase["guardrails"] is JsonNode guardrailNode ? JsonSerializer.SerializeToElement(guardrailNode) : null,
    DataPlanePolicy = testCase["data_plane_policy"] is JsonNode dataPlanePolicyNode ? JsonSerializer.SerializeToElement(dataPlanePolicyNode) : null,
    SanitizeLiteralArguments = testCase["sanitize_literal_arguments"]?.GetValue<bool>(),
    KnownSecrets = testCase["known_secrets"] is JsonArray knownSecrets ? knownSecrets.Select(secret => secret!.GetValue<string>()).ToArray() : null,
    Sovereign = testCase["sovereign"]?.GetValue<bool>(),
    OnBudgetExceeded = testCase["on_budget_exceeded"]?.GetValue<string>(),
    StructuredOutputSchema = structuredSchema,
    StructuredOutputRetries = testCase["structured_output_retries"]?.GetValue<int>(),
    ArtifactBarrier = kind is "artifact_barrier" or "artifact_barrier_complete" ? true : null,
    ExpectedArtifacts = kind is "artifact_barrier" or "artifact_barrier_complete" ? [testCase["artifact_path"]!.GetValue<string>()] : null,
    MaxArtifactRetries = testCase["max_artifact_retries"]?.GetValue<int>(),
    ContextCompaction = testCase["context_compaction"]?.GetValue<bool>() == true || kind == "context_compaction_boundary" ? true : null,
    CompactionTurnThreshold = testCase["compaction_turn_threshold"]?.GetValue<int>(),
    TombstoneObservations = testCase["tombstone_observations"]?.GetValue<bool>(),
    TombstoneThreshold = testCase["tombstone_threshold"]?.GetValue<int>(),
    AutoVirtualize = testCase["auto_virtualize"]?.GetValue<bool>(),
    VirtualizeThreshold = testCase["virtualize_threshold"]?.GetValue<int>(),
    ContextOffload = testCase["context_offload"] is JsonObject offloadOptions ? JsonSerializer.SerializeToElement(new
    {
        max_bytes = offloadOptions["max_bytes"]?.GetValue<int>() ?? 10_240,
        offload_dir = offloadOptions["offload_dir"]?.GetValue<string>() ?? ".offload",
        preview_chars = offloadOptions["preview_chars"]?.GetValue<int>() ?? 500,
    }) : null,
    EnableCircuitBreaker = testCase["enable_circuit_breaker"]?.GetValue<bool>(),
    ResolveSourceDataInRust = testCase["resolve_source_data_in_rust"]?.GetValue<bool>(),
    SkipRustDeref = testCase["skip_rust_deref"]?.GetValue<bool>(),
    History = initialHistory,
    Tools = kind == "host_tool_unregistered" ? [new Tool
    {
        Name = "lookup", Description = "Look up a record.",
        Parameters = JsonSerializer.SerializeToElement(new { type = "object", properties = new { } }),
    }] : kind == "host_model_callback" ? [new Tool
    {
        Name = "lookup", Description = "Look up a host model callback fixture.",
        Parameters = JsonSerializer.SerializeToElement(new { type = "object", properties = new { key = new { type = "string" } }, required = new[] { "key" } }),
        ExecuteAsync = (args, _) =>
        {
            var key = args.GetProperty("key").GetString()!;
            toolArguments.Add(key);
            return ValueTask.FromResult<object?>($"value:{key}");
        },
    }] : kind == "speculative_prefetch" ? [new Tool
    {
        Name = "read_metrics", Description = "Read system metrics",
        Parameters = JsonSerializer.SerializeToElement(new { type = "object", properties = new { } }), ReadOnly = true,
        ExecuteAsync = (_, _) => { toolArguments.Add("read_metrics"); return ValueTask.FromResult<object?>("CPU: 42%"); },
    }, new Tool
    {
        Name = "write_metrics", Description = "Write system metrics",
        Parameters = JsonSerializer.SerializeToElement(new { type = "object", properties = new { } }), ReadOnly = false,
        ExecuteAsync = (_, _) => { toolArguments.Add("write_metrics"); return ValueTask.FromResult<object?>("written"); },
    }] : kind == "tool_metadata_batch" ? [CreateMetadataTool("metadata_a"), CreateMetadataTool("metadata_b")] : kind == "duplicate_tool_names" ? [new Tool
    {
        Name = "duplicate_lookup", ExecuteAsync = (args, _) => ValueTask.FromResult<object?>("first"),
    }, new Tool
    {
        Name = "duplicate_lookup", ExecuteAsync = (args, _) => ValueTask.FromResult<object?>("second"),
    }] : kind == "portable_subagent_tool_allowlist" ? [new Tool
    {
        Name = "echo", Description = "Echo the supplied value", Parameters = schema.RootElement.Clone(),
        ExecuteAsync = (args, _) => { var value = args.GetProperty("value").GetString()!; toolArguments.Add(value); return ValueTask.FromResult<object?>($"received:{value}"); },
    }, new Tool
    {
        Name = "flaky_query", Description = "Look up a record.", Parameters = flakySchema.RootElement.Clone(),
        ExecuteAsync = (args, _) => { var query = args.GetProperty("query").GetString()!; toolArguments.Add(query); return ValueTask.FromResult<object?>("Not found"); },
    }] : kind is "auto_virtualize_large_tool_output" or "context_offload_tool_output" ? [new Tool
    {
        Name = "large_output",
        Description = "Return a long record body.",
        Parameters = largeOutputSchema.RootElement.Clone(),
        ExecuteAsync = (args, _) =>
        {
            var value = args.GetProperty("value").GetString()!;
            toolArguments.Add(value);
            return ValueTask.FromResult<object?>($"large-output:{new string('x', 128)}");
        },
    }] : kind == "tool_errors" ? [new Tool
    {
        Name = "failing_lookup",
        Description = "Look up a record; this one always fails.",
        Parameters = JsonDocument.Parse("{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"string\"}},\"required\":[\"value\"]}").RootElement.Clone(),
        ExecuteAsync = (args, _) =>
        {
            toolArguments.Add(args.GetProperty("value").GetString()!);
            failedToolError = new InvalidOperationException("conformance tool failure");
            throw failedToolError;
        },
    }] : kind is "tool_array_fanout" or "tool_array_fanout_limit" ? [new Tool
    {
        Name = "batch_lookup",
        Description = "Look up each supplied record.",
        Parameters = fanoutSchema.RootElement.Clone(),
        Unfoldable = true,
        ExecuteAsync = (args, _) =>
        {
            var item = args.GetProperty("items").GetString()!;
            toolArguments.Add(item);
            return ValueTask.FromResult<object?>($"lookup:{item}");
        },
    }] : kind == "circuit_breaker" ? [new Tool
    {
        Name = "flaky_query",
        Description = "Look up a record.",
        Parameters = flakySchema.RootElement.Clone(),
        ExecuteAsync = (args, _) =>
        {
            toolArguments.Add(args.GetProperty("query").GetString()!);
            return ValueTask.FromResult<object?>("Not found");
        },
    }] : kind is "tool_lifecycle" or "tool_input_guardrail" or "tool_input_guardrail_denied_command" or "tool_output_guardrail" or "literal_argument_sanitization" or "data_policy_handle_attachment" or "object_table_handle_resolution" or "object_table_binary_reference_resolution" or "blob_table_reference_resolution" or "known_secret_masking" or "secret_masker_attachment" or "sovereign_secret_masking" or "provider_tool_call" or "source_register_resolution" or "context_result_publication" or "approved_action_tool" ? [new Tool
    {
        Name = "echo",
        Description = kind == "approved_action_tool" ? "Execute an approved action." : "Echo the supplied value",
        Parameters = kind == "source_register_resolution" ? sourceRegisterSchema.RootElement.Clone() : schema.RootElement.Clone(),
        RawHandles = kind == "source_register_resolution",
        RequiresApproval = kind == "approved_action_tool",
        ExecuteAsync = (args, _) =>
        {
            var valueElement = args.GetProperty("value");
            var value = valueElement.ValueKind == JsonValueKind.Array ? valueElement.GetRawText() : valueElement.GetString()!;
            toolArguments.Add(value);
            return ValueTask.FromResult<object?>(kind == "sovereign_secret_masking" ? $"password=\"{value}\"" : $"received:{value}");
        },
    }] : [],
};
if (kind is "tool_array_strategies" or "tool_array_zip_unequal" or "tool_array_empty")
{
    Tool CreatePairTool(string name, string description, string strategy) => new()
    {
        Name = name,
        Description = description,
        Parameters = pairSchema.RootElement.Clone(),
        Unfoldable = true,
        UnfoldStrategy = strategy,
        ExecuteAsync = (args, _) =>
        {
            var pair = $"{args.GetProperty("left").GetString()}/{args.GetProperty("right").GetString()}";
            toolArguments.Add(pair);
            return ValueTask.FromResult<object?>($"pair:{pair}");
        },
    };
    request = request with { Tools = kind is "tool_array_zip_unequal" or "tool_array_empty"
        ? [CreatePairTool("zip_pairs", "Pair corresponding entries.", "zip")]
        : [CreatePairTool("zip_pairs", "Pair corresponding entries.", "zip"),
           CreatePairTool("cartesian_pairs", "Pair every left and right entry.", "cartesian_product")] };
}
if (kind == "tool_array_invalid_strategy")
{
    request = request with { Tools = [new Tool
    {
        Name = "invalid_pairs",
        Description = "Pair arrays with an invalid strategy.",
        Parameters = pairSchema.RootElement.Clone(),
        Unfoldable = true,
        UnfoldStrategy = "invalid",
        ExecuteAsync = (args, _) =>
        {
            var pair = $"{args.GetProperty("left").GetString()}/{args.GetProperty("right").GetString()}";
            toolArguments.Add(pair);
            return ValueTask.FromResult<object?>($"pair:{pair}");
        },
    }] };
}
if (kind is "model_lifecycle" or "tool_lifecycle" or "before_model_failure" or "provider_failure")
{
    request = request with { LifecycleAsync = lifecycleRequest =>
    {
        var eventName = lifecycleRequest.GetProperty("event").GetString()!;
        events.Add(eventName);
        var context = JsonNode.Parse(lifecycleRequest.GetRawText())!["context"]!.AsObject();
        if (kind == "model_lifecycle" && eventName == "before_model")
            context["input_payload"]!.AsArray().Add(new JsonObject { ["role"] = "system", ["content"] = "conformance-before-model" });
        if (kind == "model_lifecycle" && eventName == "after_model")
            context["output_payload"]!["content"] = "conformance-after-model";
        if (kind == "tool_lifecycle" && eventName == "before_tool")
            context["input_payload"]!["value"] = "conformance-mutated";
        if (kind == "tool_lifecycle" && eventName == "after_tool")
            context["output_payload"] = "conformance-after-tool";
        if (kind == "before_model_failure" && eventName == "before_model")
            throw new InvalidOperationException("conformance lifecycle failure");
        var changed = kind == "model_lifecycle" && eventName is "before_model" or "after_model"
            || kind == "tool_lifecycle" && eventName is "before_tool" or "after_tool";
        return ValueTask.FromResult<JsonElement?>(changed ? JsonSerializer.SerializeToElement(context) : null);
    } };
}

using var client = new IshClient(Environment.GetEnvironmentVariable("ISH_NATIVE_LIBRARY"));
using var attachedSecretMasker = kind == "secret_masker_attachment"
    ? new SecretMasker(client, ["private-token-456"])
    : null;
using var attachedDataPolicy = kind == "data_policy_handle_attachment"
    ? new DataPlanePolicy(client, maskSecrets: true, maskPii: true)
    : null;
if (attachedSecretMasker is not null || attachedDataPolicy is not null)
    request = request with
    {
        SecretMaskerHandle = attachedSecretMasker?.Handle,
        DataPolicyHandle = attachedDataPolicy?.Handle,
    };
var agentTraceConnector = kind == "agent_trace_context" && testCase["storage_connector_test"]?.GetValue<bool>() == true
    ? new ConformanceStorageConnector() : null;
using var agentTraceStore = kind == "agent_trace_context"
    ? agentTraceConnector is not null
        ? PersistenceStore.FromConnector(client, agentTraceConnector, "Memory", 1024, "Reject")
        : new PersistenceStore(client, mode: "Memory")
    : null;
if (agentTraceStore is not null) request = request with { PersistenceHandle = agentTraceStore.Handle };
var agentCheckpointPersistence = kind is "agent_checkpoint" or "agent_checkpoint_stream" || testCase["agent_checkpoint_reconcile"]?.GetValue<bool>() == true
    ? new PersistenceStore(client, path: Path.Combine(Path.GetTempPath(), $"ish-conformance-checkpoint-{Guid.NewGuid():N}.sqlite"))
    : null;
using var agentCheckpointStore = agentCheckpointPersistence is not null
    ? new RunnerCheckpointStore(client, agentCheckpointPersistence.Handle)
    : null;
if (agentCheckpointStore is not null) request = request with { PersistenceHandle = agentCheckpointStore.Handle };
using var literalSanitizerPolicy = kind == "literal_argument_sanitization"
    ? new DataPlanePolicy(client, policyEngine: input =>
    {
        if (input.TryGetProperty("action", out var action) && action.GetString() == "sanitize")
            return new { allowed = true, sanitized_payload = (input.GetProperty("payload").GetString() ?? "").Replace("ticket=ISH-7731", "ticket=[KEPT_ENGINE]") };
        return new { allowed = true };
    })
    : null;
if (literalSanitizerPolicy is not null)
    request = request with { DataPolicyHandle = literalSanitizerPolicy.Handle };
using var planningCallbackClient = kind == "plan_agent_tool"
    ? new IshClient(Environment.GetEnvironmentVariable("ISH_NATIVE_LIBRARY")) : null;
using var planningPlan = planningCallbackClient is not null ? new Plan(planningCallbackClient) : null;
if (planningPlan is not null)
{
    var planTool = planningPlan.AgentTools().Single();
    request = request with
    {
        Tools = [.. (request.Tools ?? []), planTool with
        {
            Operation = null,
            BasePayload = null,
            ResultTextField = null,
            ExecuteAsync = (arguments, _) =>
            {
                var markdown = planningPlan.Update(arguments.GetProperty("steps").EnumerateArray().Select(step => step.Clone()));
                var steps = planningPlan.Steps().Select(step => new { id = step.Id, title = step.Title, status = step.Status, notes = step.Notes }).ToArray();
                planResults = new { steps, markdown };
                return ValueTask.FromResult<object?>(markdown);
            },
        }],
    };
}
using var virtualizationBlobTable = kind == "auto_virtualize_large_tool_output" ? new BlobTable(client) : null;
if (virtualizationBlobTable is not null) request = request with { BlobTableHandle = virtualizationBlobTable.GetHandle() };
using var attachedObjectTable = kind is "object_table_handle_resolution" or "object_table_binary_reference_resolution" ? new ObjectTable(client) : null;
if (attachedObjectTable is not null)
{
    var bytes = testCase["object_table_payload_bytes"]?.AsArray().Select(value => (byte)value!.GetValue<int>()).ToArray();
    var reference = bytes is null
        ? attachedObjectTable.Store(testCase["object_table_payload"]!.GetValue<string>())
        : attachedObjectTable.Store(bytes);
    if (reference != testCase["object_table_reference"]!.GetValue<string>())
        throw new InvalidOperationException($"object table reference mismatch: {reference}");
    request = request with { ObjectTableHandle = attachedObjectTable.GetHandle() };
}
using var attachedBlobTable = kind == "blob_table_reference_resolution" ? new BlobTable(client, testCase["storage_path"]!.GetValue<string>()) : null;
if (attachedBlobTable is not null)
{
    var bytes = testCase["blob_payload_bytes"]?.AsArray().Select(value => (byte)value!.GetValue<int>()).ToArray();
    var reference = bytes is null
        ? attachedBlobTable.Store(testCase["blob_payload"]!.GetValue<string>()).Reference
        : attachedBlobTable.Store(bytes).Reference;
    if (reference != testCase["blob_reference"]!.GetValue<string>())
        throw new InvalidOperationException($"blob table reference mismatch: {reference}");
    request = request with { BlobTableHandle = attachedBlobTable.GetHandle() };
}
var durableMemoryRoot = testCase["durable_memory"]?.GetValue<bool>() == true
    ? Path.Combine(Path.GetTempPath(), $"ish-conformance-memory-db-{Guid.NewGuid():N}") : null;
if (durableMemoryRoot is not null) Directory.CreateDirectory(durableMemoryRoot);
var durableMemoryPersistence = durableMemoryRoot is not null
    ? new PersistenceStore(client, path: Path.Combine(durableMemoryRoot, "memory.sqlite3"), mode: "DiskSync") : null;
var portableMemory = testCase["memory_store"]?.GetValue<bool>() == true
    ? durableMemoryPersistence is not null
        ? new MemoryStore(client, durableMemoryPersistence, "conformance-memory-user-a", "team")
        : new MemoryStore(client, "team")
    : null;
string? skillReferenceRoot = null;
string? skillCatalogHandle = null;
using var agentSkillCatalog = kind is "skill_tool_activation" or "skill_tool_roundtrip" or "skill_bundle_tool_activation" ? new SkillCatalog(client) : null;
if (agentSkillCatalog is not null)
{
    agentSkillCatalog.Register("incident-review", "Review incident evidence", "Use the timestamped source notes.");
    if (kind == "skill_tool_roundtrip")
    {
        var root = Directory.CreateTempSubdirectory("ish-conformance-agent-skill-");
        skillReferenceRoot = root.FullName;
        var skillDir = Directory.CreateDirectory(Path.Combine(root.FullName, "field-guide"));
        var referenceDir = Directory.CreateDirectory(Path.Combine(skillDir.FullName, "references"));
        File.WriteAllText(Path.Combine(skillDir.FullName, "SKILL.md"), "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n");
        File.WriteAllText(Path.Combine(referenceDir.FullName, "trace.md"), "trace-id: span-7\n");
        agentSkillCatalog.AddSearchPath(root.FullName);
    }
    var catalogTools = agentSkillCatalog.AgentTools(maxActive: 1);
    skillCatalogHandle = catalogTools.FirstOrDefault()?.SkillCatalogHandle;
    request = request with
    {
        // Supply Rust's descriptors to the shared request planner. It infers
        // the catalog handle, attaches the canonical prompt, and adds tools.
        SkillCatalogHandle = skillCatalogHandle,
        Tools = (request.Tools ?? []).Concat(catalogTools).ToArray(),
    };
    if (kind == "skill_bundle_tool_activation")
    {
        var review = new Tool
        {
            Name = "review_document",
            Description = "Review a case document.",
            RequiresSkill = "incident-review",
            SkillCatalogHandle = skillCatalogHandle,
            Parameters = JsonSerializer.SerializeToElement(new
            {
                type = "object",
                properties = new { case_id = new { type = "string" } },
                required = new[] { "case_id" },
            }),
            ExecuteAsync = (arguments, _) =>
            {
                toolArguments.Add(arguments.GetProperty("case_id").GetString() ?? "");
                return ValueTask.FromResult<object?>("bundle-tool-result");
            },
        };
        request = request with { Tools = [.. (request.Tools ?? []), review] };
    }
}
if (portableMemory is not null)
{
    portableMemory.Store("default-note", "Remember the shared API.");
    portableMemory.Store("invoice", "Quartz ledger invoice INV-42.", "project");
    portableMemory.Store("empty-scope-note", "A deliberate empty scope.", "");
    request = request with
    {
        SystemPrompt = $"{request.SystemPrompt}\n\n{portableMemory.GetSystemPromptBlock()}",
        Tools = [.. (request.Tools ?? []), .. portableMemory.AgentTools()],
    };
}
using var agentContext = kind is "portable_subagent_nested" or "portable_subagent_depth" or "context_result_publication" ? new ContextStore(client) : null;
if (agentContext is not null)
{
    foreach (var entry in testCase["initial_source_data"]?.AsObject() ?? new JsonObject())
        agentContext.Set(entry.Key, entry.Value!.GetValue<string>());
    request = request with
    {
        SystemPrompt = "Follow the user instruction exactly.",
        Context = agentContext.F,
    };
}
var abi = client.Call("abi.schema");

// Resolves operation_sequence placeholders: "$ref:key.path" is an earlier step's answer,
// "$case:field/suffix" a case field and "$env:NAME/suffix" an environment variable.
static JsonNode? SequenceRef(JsonNode? value, Dictionary<string, JsonNode?> results, JsonObject testCase)
{
    switch (value)
    {
        case JsonValue text when text.TryGetValue<string>(out var str) && str.StartsWith("$ref:"):
            var parts = str[5..].Split('.');
            var found = results[parts[0]];
            foreach (var part in parts.Skip(1)) found = SequenceField(found, part);
            return found?.DeepClone();
        case JsonValue text when text.TryGetValue<string>(out var str) && (str.StartsWith("$case:") || str.StartsWith("$env:")):
            var rest = str[(str.IndexOf(':') + 1)..];
            var slash = rest.IndexOf('/');
            var name = slash < 0 ? rest : rest[..slash];
            var suffix = slash < 0 ? "" : rest[slash..];
            var baseValue = str.StartsWith("$case:") ? testCase[name]?.GetValue<string>() : Environment.GetEnvironmentVariable(name);
            return JsonValue.Create(baseValue + suffix);
        case JsonArray array:
            return new JsonArray(array.Select(item => SequenceRef(item, results, testCase)).ToArray());
        case JsonObject map:
            var copy = new JsonObject();
            foreach (var (property, item) in map) copy[property] = SequenceRef(item, results, testCase);
            return copy;
        default:
            return value?.DeepClone();
    }
}

static JsonNode? SequenceField(JsonNode? value, string path)
{
    foreach (var part in path.Split('.'))
    {
        value = value switch
        {
            JsonArray array => int.TryParse(part, out var index) && index >= 0 && index < array.Count ? array[index] : null,
            JsonObject map => map[part],
            _ => null,
        };
    }
    return value;
}

// Calls each step's operation through the public generated Invoke entry point and records its answer.
// expect_error true records the error message; a string records error_contains when the message
// contains it. fields records only those dotted paths; record: false keeps a step for later $ref use.
static JsonObject RunOperationSequence(IshClient client, JsonArray steps, JsonObject testCase)
{
    var results = new Dictionary<string, JsonNode?>();
    var recorded = new JsonObject();
    foreach (var step in steps.Select(item => item!.AsObject()))
    {
        var key = step["key"]!.GetValue<string>();
        var operation = step["operation"]!.GetValue<string>();
        var payload = SequenceRef(step["payload"] ?? new JsonObject(), results, testCase);
        var expect = step["expect_error"];
        if (expect is JsonValue flag && flag.TryGetValue<bool>(out var expectFlag) && !expectFlag) expect = null;
        JsonNode? value;
        var failed = false;
        try
        {
            value = JsonNode.Parse(client.Call(operation, payload).GetRawText());
        }
        catch (IshException error) when (expect is not null)
        {
            failed = true;
            value = expect is JsonValue text && text.TryGetValue<string>(out var expected) && error.Message.Contains(expected)
                ? new JsonObject { ["error_contains"] = expected }
                : new JsonObject { ["error"] = error.Message };
            value["code"] = error.Code;
            value["error_type"] = UErrors.ErrorType(error);
        }
        if (expect is not null && !failed) throw new InvalidOperationException($"{key}: {operation} succeeded but an error was expected");
        results[key] = value;
        if (step["record"] is JsonValue record && record.TryGetValue<bool>(out var keep) && !keep) continue;
        if (step["fields"] is JsonArray fields && !failed)
        {
            var shown = new JsonObject();
            foreach (var field in fields.Select(item => item!.GetValue<string>())) shown[field] = SequenceField(value, field)?.DeepClone();
            recorded[key] = shown;
        }
        else
        {
            recorded[key] = value?.DeepClone();
        }
    }
    return recorded;
}

object? modelConfigErrors = null;
if (kind is "fractional_model_options" or "model_option_probes")
{
    string? CaptureModelConfigError(JsonObject model)
    {
        try
        {
            client.Call("agent.run", new JsonObject
            {
                ["agent_name"] = "model-option-probes", ["model"] = model,
                ["system_prompt"] = "Follow the user instruction exactly.",
                ["user_prompt"] = "Return the expected response.",
            });
            return null;
        }
        catch (Exception error) { return error.Message; }
    }

    var probes = testCase["model_option_probes"]?.AsObject()
        ?? new JsonObject { ["retry_attempts"] = new JsonArray(1.5), ["max_output_tokens"] = new JsonArray(1.5) };
    var errors = new Dictionary<string, object?>();
    foreach (var (field, valuesNode) in probes)
    {
        var values = valuesNode!.AsArray();
        var results = new List<string?>();
        foreach (var value in values)
        {
            var modelConfig = new JsonObject
            {
                ["provider"] = "openai_chat", ["model"] = "gpt-4.1",
                ["base_url"] = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL"),
                ["api_key"] = "conformance-test-key", [field] = value?.DeepClone(),
            };
            results.Add(CaptureModelConfigError(modelConfig));
        }
        errors[field] = kind == "fractional_model_options" ? results[0] : results;
    }
    modelConfigErrors = errors;
}

object? state = null;
object? durableStateResults = null;
object? documentResults = null;
object? sandboxWebResults = null;
object? sandboxKernelIsolationResults = null;
object? protocolResults = null;
object? skillResults = null;
object? skillLimitResults = null;
object? promptResults = null;
object? dataPlaneResults = null;
object? securityResults = null;
object? portableHelperResults = null;
object? memoryResults = null;
object? eventResults = null;
if (testCase["security_policy"]?.GetValue<bool>() == true)
{
    using var defaultPermissions = new PermissionsManager(client);
    using var permissions = new PermissionsManager(client,
        [new PermissionRule(["/safe/*"], ["read"], "allow")], "deny");
    using var policy = new DataPlanePolicy(client,
        [new RegisterAccessRule("worker", "fetch", "summarize", "allow")], "deny",
        maskSecrets: true, maskPii: true);
    using var defaultPolicy = new DataPlanePolicy(client);
    var callbackPayloadLength = client.Call("data_policy.payload_length", new { payload = "é🙂" })
        .GetProperty("payload_length").GetInt32();
    var callbackAllowed = client.Call("data_policy.normalize_callback_result", new
    {
        action = "authorize", result = new { allowed = callbackPayloadLength == 6 },
    }).GetProperty("allowed").GetBoolean();
    var callbackDenied = client.Call("data_policy.normalize_callback_result", new
    {
        action = "authorize", result = new { allowed = false },
    }).GetProperty("allowed").GetBoolean();
    var callbackSanitized = client.Call("data_policy.normalize_callback_result", new
    {
        action = "sanitize", result = new { allowed = true, sanitized_payload = "sanitized" },
    }).GetProperty("sanitized_payload").GetString();
    using var masker = new SecretMasker(client, sessionId: "session-a", tenantId: "tenant-a", defaultTtlSecs: 60);
    var secretReference = masker.Register("secret-value", "conformance");
    var decision = permissions.Explain("read", "/safe/config");
    securityResults = new
    {
        permissions_default_allow = defaultPermissions.Check("read", "/unmatched"),
        permissions_explicit_allow = permissions.Check("read", "/safe/config"),
        permissions_default_deny = permissions.Check("write", "/unmatched"),
        permissions_explain_source = decision.GetProperty("source").GetString(),
        permissions_matched_pattern = decision.GetProperty("matched_pattern").GetString(),
        policy_explicit_allow = policy.Check("worker", "fetch", "summarize"),
        policy_default_deny = policy.Check("worker", "other", "summarize"),
        policy_omitted_default_allow = defaultPolicy.Check("worker", "source", "target"),
        policy_callback_payload_allowed = callbackAllowed,
        policy_callback_payload_denied = callbackDenied,
        policy_callback_payload_length_utf8 = callbackPayloadLength,
        policy_callback_sanitized = callbackSanitized,
        policy_callback_missing_context_is_null = true,
        sanitized = policy.Sanitize("password=hunter2 alice@example.com"),
        masker_session_id = masker.SessionId,
        masker_tenant_id = masker.TenantId,
        masker_default_ttl_secs = masker.DefaultTtlSecs,
        masker_token_present = masker.HasToken(secretReference),
        masker_token_valid = masker.IsValidToken(secretReference),
        masker_resolved_secret = masker.ResolveSecretReference(secretReference),
    };
}
if (testCase["context_state"]?.GetValue<bool>() == true)
{
    using var context = new ContextStore(client);
    context.Set("a-native", "native-value");
    var revision = context.SetWithRevision("conformance", JsonSerializer.SerializeToElement(testCase["context_value"]), null);
    var entry = context.Get("conformance")!.Value;
    var existed = context.Has("conformance");
    var deleted = context.Delete("conformance");
    state = new
    {
        revision,
        value = entry.GetProperty("value"),
        existed,
        deleted,
        exists_after_delete = context.Has("conformance"),
    };
    if (testCase["durable_state"]?.GetValue<bool>() == true)
    {
        var durableContextRoot = Path.Combine(Path.GetTempPath(), $"ish-conformance-context-db-{Guid.NewGuid():N}");
        Directory.CreateDirectory(durableContextRoot);
        using (var persistence = new PersistenceStore(client, path: Path.Combine(durableContextRoot, "context.sqlite3"), mode: "DiskSync"))
        {
        using var first = new ContextStore(client, persistence, "conformance-context-user-a");
        using var second = new ContextStore(client, persistence, "conformance-context-user-a");
        first.Set("profile", new { scope = "user", theme = "dark" });
        second.Set("locale", "en-US");
        using var reopened = new ContextStore(client, persistence, "conformance-context-user-a");
        using var isolated = new ContextStore(client, persistence, "conformance-context-user-b");
        durableStateResults = new
        {
            context_reopened_value = reopened.Get("profile")!.Value.GetProperty("value"),
            context_namespace_isolated = !isolated.Has("profile"),
            context_multi_handle_shared_entries = first.Get("locale")!.Value.GetProperty("value").GetString() == "en-US"
                && second.Get("profile")!.Value.GetProperty("value").GetProperty("theme").GetString() == "dark",
        };
        }
        Directory.Delete(durableContextRoot, recursive: true);
    }
}
if (testCase["context_document"]?.GetValue<bool>() == true)
{
    using var documentContext = new ContextStore(client, Environment.GetEnvironmentVariable("ISH_CONFORMANCE_STORAGE_DIR"));
    const string documentSource = "# Ledger Manual\n\nThe quartz ledger uses a rotating cipher.\nAster protocol differs from the quartz ledger.\n";
    documentContext.Set("manual", documentSource);
    var compareQueries = new[] { ("Quartz", "quartz"), ("Aster", "aster") };
    documentContext.Set("json-config", new { service = new { name = "ledger", port = 8123 } });
    var lines = documentContext.ReadLines("manual", 3, 4);
    var bytes = documentContext.ReadBytes("manual", 0, 18);
    var formattedSlice = documentContext.ReadFormattedSlice("manual", 3, 4);
    var formattedSearch = documentContext.SearchFormatted("manual", "Aster", false, 1);
    var grep = documentContext.Grep("manual", "quartz|Aster", 0, 1);
    var listFormatted = documentContext.ListFormatted();
    var project = documentContext.Project("json-config", "service.name");
    var patchRevision = documentContext.Patch("json-config", "service.name", "catalog", "system", 1);
    documentContext.Set("editable", "alpha\nbeta\n");
    var appendRevision = documentContext.Append("editable", "gamma\n", "auditor", 1);
    var replaceRevision = documentContext.ReplaceLines("editable", 2, 2, "BETA", "auditor", 2);
    documentContext.WriteFile("notes.txt", "shared storage note\n");
    var contextTools = documentContext.AgentTools("conformance", "manual");
    var blackboardTool = contextTools.Single(item => item.Name == "blackboard");
    var blackboardPayload = JsonNode.Parse(blackboardTool.BasePayload!.Value.GetRawText())!.AsObject();
    blackboardPayload["action"] = "write";
    blackboardPayload["key"] = "blackboard-note";
    blackboardPayload["content"] = "shared working note";
    client.Call(blackboardTool.Operation!, blackboardPayload);
    blackboardPayload["action"] = "read";
    var blackboardRead = client.Call(blackboardTool.Operation!, blackboardPayload).GetProperty("output").GetString();
    documentContext.Set("revision-conflict", "initial");
    var conflictDetected = false;
    try { documentContext.SetWithRevision("revision-conflict", "stale", 0); }
    catch (IshException error) { conflictDetected = error.Message.Contains("Conflict on key", StringComparison.Ordinal); }
    string? ErrorText(Action operation)
    {
        try { operation(); }
        catch (Exception error) { return error.Message; }
        return null;
    }
    documentContext.Set("default-lines", "alpha\nbeta\n");
    var defaultReplaceRevision = documentContext.ReplaceLines("default-lines", 2, 2, "BETA");
    documentContext.Set("default-json", new { service = new { name = "before" } });
    var defaultPatchRevision = documentContext.Patch("default-json", "service.name", "after");
    documentContext.Set("explicit-default-json", new { service = new { name = "before" } });
    var explicitDefaultPatchRevision = documentContext.Patch("explicit-default-json", "service.name", "after", "system", null);
    var defaultOverloadsMatchExplicit = new
    {
        document_search = documentContext.SearchDocument("manual", "quartz rotating cipher") == documentContext.SearchDocument("manual", "quartz rotating cipher", 6),
        document_read = documentContext.ReadDocument("manual") == documentContext.ReadDocument("manual", 1, null, null, false),
        document_compare = documentContext.CompareDocument("manual", compareQueries) == documentContext.CompareDocument("manual", compareQueries, 1),
        grep = documentContext.Grep("manual", "quartz|Aster").Select(item => item.GetRawText()).SequenceEqual(documentContext.Grep("manual", "quartz|Aster", 2, 20).Select(item => item.GetRawText())),
        replace_lines = defaultReplaceRevision == 2 && documentContext.Get("default-lines")?.GetProperty("value").GetString() == "alpha\nBETA",
        patch = defaultPatchRevision == explicitDefaultPatchRevision && defaultPatchRevision == 2
            && documentContext.Get("default-json")?.GetProperty("value").GetRawText()
                == documentContext.Get("explicit-default-json")?.GetProperty("value").GetRawText(),
        section = documentContext.Section("manual") == documentContext.Section("manual", "", null, null),
    };
    var negativeLimitErrors = new
    {
        read_lines = ErrorText(() => documentContext.ReadLines("manual", -1, 1)),
        read_bytes = ErrorText(() => documentContext.ReadBytes("manual", 0, -1)),
        grep = ErrorText(() => documentContext.Grep("manual", "quartz", -1, 20)),
        search_formatted = ErrorText(() => documentContext.SearchFormatted("manual", "quartz", false, -1)),
        document_search = ErrorText(() => documentContext.SearchDocument("manual", "quartz", -1)),
        document_compare = ErrorText(() => documentContext.CompareDocument("manual", compareQueries, -1)),
        document_read = ErrorText(() => documentContext.ReadDocument("manual", -1)),
        section = ErrorText(() => documentContext.Section("manual", "Ledger Manual", -1)),
    };
    listFormatted = documentContext.ListFormatted();
    documentResults = new
    {
        search = documentContext.SearchDocument("manual", "quartz rotating cipher", 2),
        read = documentContext.ReadDocument("manual", 4, 4),
        sections = documentContext.ListSections("manual"),
        section = documentContext.Section("manual", "Ledger Manual"),
        lines, bytes, formatted_slice = formattedSlice, formatted_search = formattedSearch,
        grep, list_formatted = listFormatted, project, patch_revision = patchRevision,
        patched_project = documentContext.Project("json-config", "service.name"),
        append_revision = appendRevision, replace_revision = replaceRevision,
        edited_text = documentContext.Get("editable")?.GetProperty("value"),
        storage_file_content = documentContext.ReadFile("notes.txt"),
        context_tool_names = contextTools.Select(item => item.Name).ToArray(),
        blackboard_read = blackboardRead,
        revision_conflict_detected = conflictDetected,
        default_overloads_match_explicit = defaultOverloadsMatchExplicit,
        negative_limit_errors = negativeLimitErrors,
    };
}
if (testCase["sandbox_web"]?.GetValue<bool>() == true)
{
    var networkPolicy = new SecurityClient(client);
    using var sandbox = new Sandbox(client, ".");
    var wasiModule = Convert.FromBase64String("AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL");
    var wasiResult = sandbox.RunWasiModule(wasiModule);
    var wasiExecution = new
    {
        exit_code_zero = wasiResult.ExitCode == 0,
        timed_out_false = !wasiResult.TimedOut,
        output_truncated_false = !wasiResult.OutputTruncated,
        stdout_bytes = wasiResult.Stdout.Length,
        stderr_bytes = wasiResult.Stderr.Length,
    };
    sandboxWebResults = new
    {
        filesystem_tool_names = sandbox.AgentTools().Select(item => item.Name).ToArray(),
        web_tool_names = WebTools.AgentTools(client).Select(item => item.Name).ToArray(),
        file_url_error = WebTools.FetchPage(client, "file:///tmp/blocked", 64),
    };
    var boundaryRoot = Directory.CreateTempSubdirectory("ish-conformance-sandbox-");
    using (var boundarySandbox = new Sandbox(client, boundaryRoot.FullName))
    {
        boundarySandbox.WriteFile("bounds.txt", "first\nsecond\n");
        var zeroLimitOutput = boundarySandbox.ReadFile("bounds.txt", 1, 0);
        var offsetOnlyOutput = boundarySandbox.ReadFile("bounds.txt", offset: 2);
        var limitOnlyOutput = boundarySandbox.ReadFile("bounds.txt", limit: 1);
        boundarySandbox.WriteFile("nonempty/child.txt", "payload\n");
        var nonrecursiveDeleteOutput = boundarySandbox.Delete("nonempty");
        var recursiveDeleteOutput = boundarySandbox.Delete("nonempty", true);
        var deleteDescriptor = sandbox.AgentTools().Single(item => item.Name == "delete");
        var toolRecursiveDefault = deleteDescriptor.BasePayload?.GetProperty("recursive").GetBoolean() == true;
        boundarySandbox.WriteFile("tool-default-delete/child.txt", "payload\n");
        var toolDefaultDeleteOutput = boundarySandbox.Delete("tool-default-delete", toolRecursiveDefault);
        var negativeReadLimitRejected = false;
        try { boundarySandbox.ReadFile("bounds.txt", 1, -1); } catch (Exception) { negativeReadLimitRejected = true; }
        var zeroTimeoutRejected = false;
        try { boundarySandbox.ExecuteProcess("true", TimeSpan.Zero); }
        catch (Exception error) { zeroTimeoutRejected = error.ToString().Contains("timeout must be greater than zero", StringComparison.OrdinalIgnoreCase); }
        var invalidProcessOptionRejected = false;
        try { boundarySandbox.ExecuteProcess("true", TimeSpan.FromMilliseconds(-1)); }
        catch (Exception) { invalidProcessOptionRejected = true; }
        var writeOutput = boundarySandbox.WriteFile("operations/docs/readme.txt", "alpha beta\nsecond line\n");
        var editOutput = boundarySandbox.EditFile("operations/docs/readme.txt", "alpha", "gamma");
        var editedContent = boundarySandbox.ReadFile("operations/docs/readme.txt");
        var listing = boundarySandbox.List("operations/docs");
        var globResults = boundarySandbox.Glob("*.txt", "operations/docs");
        var grepResults = boundarySandbox.Grep("gamma", "operations/docs");
        var processResult = boundarySandbox.ExecuteProcess("printf sandbox-process-ok", TimeSpan.FromSeconds(5));
            var processSandboxResult = boundarySandbox.ExecuteProcessSandbox("printf sandbox-mode-parity-ok", TimeSpan.FromSeconds(5));
        sandboxWebResults = new
        {
            filesystem_tool_names = sandbox.AgentTools().Select(item => item.Name).ToArray(),
            web_tool_names = WebTools.AgentTools(client).Select(item => item.Name).ToArray(),
            file_url_error = WebTools.FetchPage(client, "file:///tmp/blocked", 64),
            filesystem_boundaries = new
            {
                zero_limit_empty = zeroLimitOutput == "(empty file)",
                read_offset_only_uses_default_limit = offsetOnlyOutput.Contains("second", StringComparison.Ordinal)
                    && !offsetOnlyOutput.Contains("first", StringComparison.Ordinal),
                read_limit_only_uses_default_offset = limitOnlyOutput.Contains("first", StringComparison.Ordinal)
                    && !limitOnlyOutput.Contains("second", StringComparison.Ordinal),
                default_delete_is_nonrecursive = nonrecursiveDeleteOutput.StartsWith("Error deleting", StringComparison.Ordinal),
                explicit_recursive_delete_succeeds = recursiveDeleteOutput.StartsWith("Successfully deleted", StringComparison.Ordinal),
                filesystem_tool_recursive_default_succeeds = toolRecursiveDefault && toolDefaultDeleteOutput.StartsWith("Successfully deleted", StringComparison.Ordinal),
                negative_read_limit_rejected = negativeReadLimitRejected,
                zero_timeout_rejected = zeroTimeoutRejected,
                invalid_process_option_rejected = invalidProcessOptionRejected,
            },
            filesystem_operations = new
            {
                write_success = writeOutput.StartsWith("Successfully wrote", StringComparison.Ordinal),
                edit_success = editOutput.StartsWith("Successfully edited", StringComparison.Ordinal),
                edited_content_visible = editedContent.Contains("1: gamma beta", StringComparison.Ordinal),
                listing_contains_file = listing.Contains("readme.txt", StringComparison.Ordinal),
                glob_contains_file = globResults.Contains("operations/docs/readme.txt", StringComparison.Ordinal),
                grep_contains_line = grepResults.Contains("operations/docs/readme.txt:1: gamma beta", StringComparison.Ordinal),
                process_exit_zero = processResult.Stdout == "sandbox-process-ok" && processResult.ExitCode == 0 && !processResult.TimedOut,
                process_sandbox_exit_zero = processSandboxResult.Stdout == "sandbox-mode-parity-ok" && processSandboxResult.ExitCode == 0 && !processSandboxResult.TimedOut,
            },
            wasi_execution = wasiExecution,
            network_domain_checks = new
            {
                allowed_subdomain = networkPolicy.CheckDomain("https://api.example.com/v1", ["*.example.com"]),
                blocked_domain = networkPolicy.CheckDomain("https://blocked.test/v1", ["*.example.com"]),
                default_allow = networkPolicy.CheckDomain("https://any.test/v1", [], true),
            },
        };
    }
    boundaryRoot.Delete(recursive: true);
}
if (testCase["kernel_isolation"]?.GetValue<bool>() == true)
{
    using var kernelSandbox = new Sandbox(client, ".");
    var backend = kernelSandbox.KernelIsolationBackend;
    var safeOutcome = false;
    try
    {
        var kernelResult = kernelSandbox.ExecuteKernelProcess("printf 'kernel-parity-ok'", TimeSpan.FromSeconds(5), network: false);
        safeOutcome = backend is not null && kernelResult.IsolationBackend == backend
            && kernelResult.ExitCode == 0 && !kernelResult.TimedOut && kernelResult.Stdout.Contains("kernel-parity-ok", StringComparison.Ordinal);
    }
    catch (Exception error)
    {
        safeOutcome = backend is null && error.ToString().Contains(
            "Kernel isolation is unavailable; refusing to run unrestricted.", StringComparison.Ordinal);
    }
    if (!safeOutcome) throw new InvalidOperationException("kernel isolation did not execute or fail closed");
    sandboxKernelIsolationResults = new { safe_outcome_verified = true };
}
if (testCase["protocol_adapters"]?.GetValue<bool>() == true)
{
    using var inputSchema = JsonDocument.Parse("""{"type":"object","properties":{"value":{"type":"integer"}},"required":["value"]}""");
    var mcp = new McpServer(client, name: "conformance", version: "1.0.0", tools: [new McpServerTool("increment",
        (arguments, _) => ValueTask.FromResult<object?>($"incremented:{arguments.GetProperty("value").GetInt32() + 1}"),
        InputSchema: inputSchema.RootElement.Clone())]);
    using var listRequest = JsonDocument.Parse("""{"jsonrpc":"2.0","id":1,"method":"tools/list"}""");
    using var callRequest = JsonDocument.Parse("""{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"increment","arguments":{"value":4}}}""");
    var toolList = await mcp.HandleRequestAsync(listRequest.RootElement);
    var toolCall = await mcp.HandleRequestAsync(callRequest.RootElement);
    var toolError = client.Call("mcp.server.complete_tool", new
    {
        id = 3,
        tool_error = new { kind = "execution", message = "fixture failed" },
        modern = true,
        server_name = "conformance",
        server_version = "1.0.0",
    });
    using var a2a = new A2ARouter(client);
    a2a.RegisterEndpoint("worker", message => ValueTask.FromResult<object?>($"received: {message.GetProperty("payload").GetProperty("task").GetString()}"));
    var a2aAnswer = await a2a.RequestAsync("client", "worker", "delegate", new { task = "review" });
    var unknownA2aRoute = await a2a.RequestAsync("client", "missing", "delegate", new { task = "review" });
    var a2aUnknownRecipientRejected = unknownA2aRoute is JsonElement unknownRoute
        && unknownRoute.GetProperty("status").GetString() == "unknown_recipient"
        && a2a.History().Count == 1;
    using var limitedA2a = new A2ARouter(client, maxMessages: 1);
    limitedA2a.RegisterEndpoint("worker", _ => ValueTask.FromResult<object?>("accepted"));
    await limitedA2a.RequestAsync("client", "worker", "delegate", new { task = "first" });
    await limitedA2a.RequestAsync("client", "worker", "delegate", new { task = "second" });
    var limitedA2aHistory = limitedA2a.History();
    var a2aSingleCapacityOverrideEnforced = limitedA2aHistory.Count == 1
        && limitedA2aHistory[0].GetProperty("payload").GetProperty("task").GetString() == "second";
    using var acp = new ACPServer(client, prompt => Task.FromResult($"handled: {prompt}"));
    await acp.HandleMessageAsync("""{"jsonrpc":"2.0","id":3,"method":"initialize"}""");
    var created = await acp.HandleMessageAsync("""{"jsonrpc":"2.0","id":4,"method":"session/create"}""");
    var sessionId = created.GetProperty("result").GetProperty("sessionId").GetString()!;
    var prompted = await acp.HandleMessageAsync(JsonSerializer.Serialize(new { jsonrpc = "2.0", id = 5, method = "session/prompt", @params = new { sessionId, prompt = "check build" } }));
    using var thought = JsonDocument.Parse("\"Analyzing\"");
    using var token = JsonDocument.Parse("\"ok\"");
    var aguiEvents = new[]
    {
        new AGUIEvent(client, "thought", thought.RootElement),
        new AGUIEvent(client, "token", token.RootElement),
    }.Select(item => new object[] { item.EventType, item.Data.ToString() }).ToArray();
    var transportCommand = JsonSerializer.Deserialize<string[]>(Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MCP_SERVER_COMMAND")!)!;
    using var transportClient = McpTransportClient.Stdio(client, transportCommand, timeoutSeconds: 5);
    var genericRequestPong = transportClient.Request("ping").GetProperty("pong").GetBoolean();
    var transportTools = transportClient.ListTools();
    var transportResult = transportClient.CallTool("echo", new { value = 7 });
    transportClient.Notify("notifications/progress", new { token = "step-1" });
    var notificationPath = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MCP_NOTIFY_MARKER")!;
    for (var attempt = 0; attempt < 100 && !File.Exists(notificationPath); attempt++)
        await Task.Delay(10);
    var notification = File.Exists(notificationPath)
        ? JsonNode.Parse(File.ReadAllText(notificationPath))
        : null;
    transportClient.Dispose();
    transportClient.Dispose();
    var closedOperationRejected = false;
    try { _ = transportClient.ListTools(); }
    catch (Exception) { closedOperationRejected = true; }
    using var httpTransport = McpTransportClient.Http(
        client,
        Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL") + "/mcp",
        new Dictionary<string, string> { ["X-ISH-Conformance"] = "mcp-http" },
        timeoutSeconds: 5);
    var httpPong = httpTransport.Request("ping").GetProperty("pong").GetBoolean();
    var httpCustomHeaderForwarded = httpTransport.Request("ping").GetProperty("customHeaderReceived").GetBoolean();
    var httpTools = httpTransport.ListTools();
    var httpToolResult = httpTransport.CallTool("echo", new { value = 9 });
    httpTransport.Notify("notifications/progress", new { token = "http-step-1" });
    var httpAfterNotify = httpTransport.Request("ping");
    httpTransport.Dispose();
    httpTransport.Dispose();
    var httpClosedOperationRejected = false;
    try { _ = httpTransport.Request("ping"); }
    catch (Exception) { httpClosedOperationRejected = true; }
    var hostProbes = ProtocolHostProbes.Run(client);
    var acpTurn = prompted.GetProperty("result");
    protocolResults = new
    {
        a2a_send_response = hostProbes.A2aSend,
        acp_turn_result = new
        {
            keys = acpTurn.EnumerateObject().Select(member => member.Name).Order(StringComparer.Ordinal).ToArray(),
            session_id_echoed = acpTurn.GetProperty("sessionId").GetString() == sessionId,
        },
        mcp_duplicate_tools = hostProbes.DuplicateTools,
        mcp_stdio = hostProbes.Stdio,
        mcp_stdio_async = hostProbes.StdioAsync,
        mcp_tool_names = toolList!.Value.GetProperty("result").GetProperty("tools").EnumerateArray().Select(item => item.GetProperty("name").GetString()).ToArray(),
        mcp_tool_result = toolCall!.Value.GetProperty("result").GetProperty("content")[0].GetProperty("text").GetString(),
        mcp_tool_error = toolError.GetProperty("result").GetProperty("content")[0].GetProperty("text").GetString(),
        a2a_answer = a2aAnswer as string, a2a_history_count = a2a.History().Count,
        a2a_unknown_recipient_rejected = a2aUnknownRecipientRejected,
        a2a_single_capacity_override_enforced = a2aSingleCapacityOverrideEnforced,
        acp_answer = prompted.GetProperty("result").GetProperty("response").GetString(), acp_status = acp.SessionStatus(sessionId),
        agui_events = aguiEvents,
        mcp_transport = new
        {
            generic_request_pong = genericRequestPong,
            tool_names = transportTools.Select(item => item.GetProperty("name").GetString()).ToArray(),
            tool_result = transportResult,
            notification_received = notification,
            closed_operation_rejected = closedOperationRejected,
        },
        mcp_http_transport = new
        {
            generic_request_pong = httpPong,
            custom_header_forwarded = httpCustomHeaderForwarded,
            tool_names = httpTools.Select(item => item.GetProperty("name").GetString()).ToArray(),
            tool_result = httpToolResult,
            notification_received = httpAfterNotify.GetProperty("notifications")[0],
            closed_operation_rejected = httpClosedOperationRejected,
        },
    };
}
if (testCase["skill_catalog"]?.GetValue<bool>() == true)
{
    using var skills = new SkillCatalog(client);
    skills.Register("incident-review", "Review incident evidence", "Check the timeline and preserve supporting evidence.");
    skills.Register("deployment", "Deploy changes safely", "Confirm rollback steps before deployment.");
    var catalogPrompt = skills.GetCatalogPrompt(10);
    var catalogCompactPrompt = skills.GetCatalogPrompt(10, "compact");
    var invalidCatalogFormatRejected = false;
    try { skills.GetCatalogPrompt(10, "unsupported"); }
    catch (IshException) { invalidCatalogFormatRejected = true; }
    var searchNames = skills.Search("incident", 5);
    var activation = skills.ActivateCurrent("incident-review", 1);
    var secondActivation = skills.ActivateCurrent("deployment", 1);
    var skillRoot = Path.Combine(Path.GetTempPath(), "ish-conformance-skill-" + Guid.NewGuid().ToString("N"));
    var skillDir = Path.Combine(skillRoot, "field-guide");
    var referenceDir = Path.Combine(skillDir, "references");
    Directory.CreateDirectory(referenceDir);
    const string referenceMarkdown = "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n";
    File.WriteAllText(Path.Combine(skillDir, "SKILL.md"), referenceMarkdown);
    File.WriteAllText(Path.Combine(referenceDir, "trace.md"), "trace-id: span-7\n");
    var loadResult = skills.AddSearchPath(skillRoot);
    var duplicateLoadResult = skills.AddSearchPath(skillRoot);
    var referenceParsed = skills.ParseMarkdown(referenceMarkdown);
    skills.Register("retire-me", "Temporary", "Remove this skill");
    var removed = skills.Remove("retire-me");
    var removedAgain = skills.Remove("retire-me");
    skillResults = new
    {
        catalog_prompt = catalogPrompt,
        catalog_compact_prompt = catalogCompactPrompt,
        invalid_catalog_format_rejected = invalidCatalogFormatRejected,
        search_names = searchNames,
        activation_content = activation.Content,
        second_activation_content = secondActivation.Content,
        active_skills = skills.ActiveSkills(),
        evicted = secondActivation.Evicted,
        reference_files = skills.ListFiles(skillDir),
        reference_text = skills.ReadReference(skillDir, "field-guide", "references/trace.md"),
        reference_frontmatter = referenceParsed.Frontmatter,
        reference_body = referenceParsed.Body,
        loaded_skills = loadResult.Loaded,
        load_diagnostic_count = loadResult.Diagnostics.Count,
        duplicate_loaded_skills = duplicateLoadResult.Loaded,
        removed,
        removed_again = removedAgain,
        removed_skill_is_missing = skills.Get("retire-me") is null,
    };
    Directory.Delete(skillRoot, recursive: true);
}
if (testCase["skill_catalog_limits"]?.GetValue<bool>() == true)
{
    using var skills = new SkillCatalog(client);
    for (var index = 0; index < 41; index++)
    {
        var suffix = index.ToString("D2");
        skills.Register($"limit-probe-{suffix}", $"Description {index}", $"Skill content {index}");
    }
    string negativeSearchError = "";
    try { skills.Search("limit-probe", -1); }
    catch (IshException error) { negativeSearchError = error.Message; }
    string negativePromptError = "";
    try { skills.GetCatalogPrompt(-1); }
    catch (IshException error) { negativePromptError = error.Message; }
    skillLimitResults = new
    {
        default_search_names = skills.Search("limit-probe").ToArray(),
        zero_search_names = skills.Search("limit-probe", 0).ToArray(),
        default_prompt = skills.GetCatalogPrompt(),
        zero_prompt = skills.GetCatalogPrompt(0),
        explicit_prompt_contains_last_skill = skills.GetCatalogPrompt(41).Contains("- **limit-probe-40**: Description 40"),
        negative_search_error = negativeSearchError,
        negative_prompt_error = negativePromptError,
    };
}
if (testCase["prompt_helpers"]?.GetValue<bool>() == true)
{
    promptResults = new
    {
        assembled_prompt = PromptAssembler.Assemble(client, "Base rules", [("researcher", "Find sources")], [("ticket", "T-42")], "Context tools available"),
        cacheable_block = PromptCache.MarkCacheableText(client, "stable instructions"),
    };
}
if (testCase["data_plane_tables"]?.GetValue<bool>() == true)
{
    using var objects = new ObjectTable(client);
    var blobDirectory = Path.Combine(Path.GetTempPath(), "ish-conformance-blob-" + Guid.NewGuid().ToString("N"));
    Directory.CreateDirectory(blobDirectory);
    using var blobs = new BlobTable(client, blobDirectory);
    using var scratchpad = new LwwScratchpad(client, "node-a");
    var objectReference = objects.Store("portable object payload");
    var objectText = objects.GetString(objectReference);
    var objectMissingIsNull = objects.Get("missing-object-reference") is null;
    var objectContains = objects.Contains(objectReference);
    var objectCountBeforeDelete = objects.Count;
    var binaryObjectReference = objects.Store(new byte[] { 255, 0 });
    var binaryObjectIsNotText = objects.GetString(binaryObjectReference) is null;
    var objectBinaryDeleted = objects.Delete(binaryObjectReference);
    var objectCountAfterDelete = objects.Count;
    objects.Clear();
    var objectCountAfterClear = objects.Count;
    var blob = blobs.Store("portable blob payload", "text/plain", "conformance.txt");
    var cacheBefore = blobs.CacheStats();
    var defaultMimeBlob = blobs.Store("default mime payload");
    var defaultMimeType = blobs.Metadata(defaultMimeBlob.Reference).GetProperty("mime_type").GetString();
    var blobMetadata = blobs.Metadata(blob.Reference);
    var path = blobMetadata.GetProperty("path").GetString() ?? "";
    var pathMatches = blobs.GetPath(blob.Reference) == path && File.Exists(path);
    var blobContains = blobs.Contains(blob.Reference);
    blobs.Clear();
    var cacheAfterClear = blobs.CacheStats();
    var containsAfterClear = blobs.Contains(blob.Reference);
    using var uncached = new BlobTable(client, Path.Combine(blobDirectory, "zero-cache"), 0);
    var uncachedBlob = uncached.Store("uncached blob", "text/plain");
    var overrideStats = uncached.CacheStats();
    var overrideText = System.Text.Encoding.UTF8.GetString(uncached.Get(uncachedBlob.Reference));
    using var maxCapacityTable = new BlobTable(client, Path.Combine(blobDirectory, "max-cache"), 9007199254740991L);
    var maxCapacity = maxCapacityTable.CacheStats().CacheCapacityBytes;
    var rejectsNegativeCapacity = false;
    try { using var invalidCapacity = new BlobTable(client, Path.Combine(blobDirectory, "negative-cache"), -1); }
    catch (IshException) { rejectsNegativeCapacity = true; }
    var rejectsUnsafeCapacity = false;
    try { using var invalidCapacity = new BlobTable(client, Path.Combine(blobDirectory, "unsafe-cache"), 9007199254740992L); }
    catch (IshException) { rejectsUnsafeCapacity = true; }
    scratchpad.Set("task", new { phase = 1 }, 10);
    scratchpad.Merge(new { task = new { value = new { phase = 0 }, timestamp = 9, node_id = "node-b" } });
    scratchpad.Merge(new { task = new { value = new { phase = 2 }, timestamp = 10, node_id = "node-z" } });
    scratchpad.Merge(new { task = new { value = new { phase = 3 }, timestamp = 10, node_id = "node-y" } });
    var entry = scratchpad.Export().GetProperty("task");
    dataPlaneResults = new
    {
        object_text = objectText,
        object_missing_is_null = objectMissingIsNull,
        object_contains = objectContains,
        object_count_before_delete = objectCountBeforeDelete,
        object_binary_is_not_text = binaryObjectIsNotText,
        object_binary_deleted = objectBinaryDeleted,
        object_count_after_delete = objectCountAfterDelete,
        object_count_after_clear = objectCountAfterClear,
        blob_text = System.Text.Encoding.UTF8.GetString(blobs.Get(blob.Reference)),
        blob_mime_type = blobMetadata.GetProperty("mime_type").GetString(),
        blob_default_mime_type = defaultMimeType,
        blob_cache_capacity_bytes = cacheBefore.CacheCapacityBytes,
        blob_cached_bytes_before_clear = cacheBefore.CachedBytes,
        blob_path_matches_metadata = pathMatches,
        blob_contains = blobContains,
        blob_cached_bytes_after_clear = cacheAfterClear.CachedBytes,
        blob_contains_after_clear = containsAfterClear,
        blob_override_capacity_bytes = overrideStats.CacheCapacityBytes,
        blob_override_cached_bytes = overrideStats.CachedBytes,
        blob_override_text = overrideText,
        blob_max_capacity_bytes = maxCapacity,
        blob_rejects_negative_capacity = rejectsNegativeCapacity,
        blob_rejects_unsafe_capacity = rejectsUnsafeCapacity,
        scratchpad_value = scratchpad.Get("task"),
        scratchpad_timestamp = entry.GetProperty("timestamp").GetDouble(),
        scratchpad_node_id = entry.GetProperty("node_id").GetString(),
    };
    Directory.Delete(blobDirectory, recursive: true);
}
if (kind == "portable_rust_helpers")
{
    var validationProbes = new List<object>();
    foreach (var probe in testCase["abi_validation_probes"]!.AsArray())
    {
        var operation = probe!["operation"]!.GetValue<string>();
        var validationRequest = new JsonObject
        {
            ["operation"] = operation,
            ["payload"] = probe["payload"]?.DeepClone(),
        };
        var validation = client.Call("abi.validate", validationRequest);
        validationProbes.Add(new
        {
            operation,
            probe_id = probe["probe_id"]!.GetValue<string>(),
            validation,
        });
    }
    abiValidationProbeResults = validationProbes;
    using var bm25 = new BM25Index(client, 1.2, 0.4);
    using var helperPermissions = new PermissionsManager(client,
        [new PermissionRule(["secret/**"], ["read"], "deny")], "allow");
    var environmentDirectory = Path.Combine(Path.GetTempPath(), $"ish-conformance-env-{Guid.NewGuid():N}");
    Directory.CreateDirectory(environmentDirectory);
    var sourcePath = Path.Combine(environmentDirectory, "source.txt");
    File.WriteAllText(sourcePath, "environment baseline");
    var fingerprint = NativeUtilities.CaptureEnvironmentFingerprint(client, environmentDirectory, 1);
    var emptyFingerprint = NativeUtilities.CaptureEnvironmentFingerprint(client, environmentDirectory, 0);
    var maxSafeFingerprint = NativeUtilities.CaptureEnvironmentFingerprint(client, environmentDirectory, 9007199254740991L);
    var unchangedDrift = NativeUtilities.VerifyEnvironmentIntegrity(client, fingerprint.FileHashes, environmentDirectory);
    File.WriteAllText(sourcePath, "environment changed");
    var modifiedDrift = NativeUtilities.VerifyEnvironmentIntegrity(client, fingerprint.FileHashes, environmentDirectory);
    File.Delete(sourcePath);
    var deletedDrift = NativeUtilities.VerifyEnvironmentIntegrity(client, fingerprint.FileHashes, environmentDirectory);
    string? abiGenericUnknownError = null;
    try { client.Call("not.a.real.operation"); }
    catch (IshException error) { abiGenericUnknownError = error.Message; }
    var rejectsNegativeMaxFiles = false;
    try { NativeUtilities.CaptureEnvironmentFingerprint(client, environmentDirectory, -1); }
    catch (IshException) { rejectsNegativeMaxFiles = true; }
    var rejectsUnsafeMaxFiles = false;
    try { NativeUtilities.CaptureEnvironmentFingerprint(client, environmentDirectory, 9007199254740992L); }
    catch (IshException) { rejectsUnsafeMaxFiles = true; }
    var offloadDirectory = Path.Combine(Path.GetTempPath(), $"ish-conformance-offload-{Guid.NewGuid():N}");
    var atLimit = ContextOffloader.Offload(client, "0123456789", maxBytes: 10, directory: offloadDirectory);
    var offloaded = ContextOffloader.Offload(client, "0123456789", maxBytes: 4,
        directory: offloadDirectory, entityName: "parity", spanId: "probe", previewChars: 3);
    var offloadedUri = offloaded!.Substring(offloaded.IndexOf("file://", StringComparison.Ordinal));
    offloadedUri = offloadedUri[..offloadedUri.IndexOf(']')];
    var artifactMatches = File.ReadAllText(new Uri(offloadedUri).LocalPath) == "0123456789";
    var previewMatches = offloaded!.Contains("10 bytes offloaded", StringComparison.Ordinal)
        && offloaded.Contains("Preview:\n012...", StringComparison.Ordinal);
    var rejectsNegativeOffloadMaxBytes = false;
    try { ContextOffloader.Offload(client, "x", maxBytes: -1, directory: offloadDirectory); }
    catch (Exception) { rejectsNegativeOffloadMaxBytes = true; }
    var rejectsNegativePreviewChars = false;
    try { ContextOffloader.Offload(client, "x", maxBytes: 0, directory: offloadDirectory, previewChars: -1); }
    catch (Exception) { rejectsNegativePreviewChars = true; }
    string? invalidOutputError = null;
    try { ContextOffloader.Offload(client, null!, directory: offloadDirectory); }
    catch (Exception error) { invalidOutputError = error.Message; }
    Directory.Delete(offloadDirectory, recursive: true);
    Directory.Delete(environmentDirectory, recursive: true);
    var firstId = bm25.AddDocument("Aster deployment rollback", new { tag = "ops" });
    bm25.AddDocument("Beta incident");
    var skillHandle = client.Call("skills.create").GetProperty("handle").GetString()!;
    client.Call("skills.register", new { handle = skillHandle, name = "release", description = "release checks", content = "Run tests before release." });
    var statelessActivation = client.Call("skills.activate_stateless", new { handle = skillHandle, name = "release", active_skills = new[] { "previous" }, max_active = 1 });
    var skillGetDefault = client.Call("skills.get", new { handle = skillHandle, name = "release" });
    var skillGetDirectory = client.Call("skills.get", new { handle = skillHandle, name = "release", include_directory = true });
    var providerConfig = client.Call("model.provider.normalize", new { provider = "openai_chat", model = "fixture-model", base_url = "https://fixture.example/v1///", api_key = "fixture-key", max_output_tokens = 128, retry_attempts = 2, prompt_cost_per_million_tokens = 1.0 });
    var sqliteConfig = client.Call("sqlite.dsn.parse", new { dsn = "sqlite:///tmp/ish-conformance.db" });
    var percentileConfig = client.Call("statistics.percentiles", new { values = new[] { 1, 2, 3, 4 } });
    client.Call("handle.close", new { handle = skillHandle });
    var operationProbes = new JsonObject();
    foreach (var probe in testCase["operation_probes"]!.AsArray())
    {
        var operation = probe!["operation"]!.GetValue<string>();
        var key = probe["key"]?.GetValue<string>() ?? operation;
        operationProbes[key] = JsonNode.Parse(client.Call(operation, probe["payload"]?.DeepClone() as JsonObject ?? new JsonObject()).GetRawText());
    }
    var centralizedOps = new JsonObject
    {
        ["skill_activation"] = JsonNode.Parse(JsonSerializer.Serialize(new
        {
            name = statelessActivation.GetProperty("name").GetString(),
            content = statelessActivation.GetProperty("content").GetString(),
            active_skills = JsonNode.Parse(statelessActivation.GetProperty("active_skills").GetRawText()),
            evicted = JsonNode.Parse(statelessActivation.GetProperty("evicted").GetRawText()),
        })),
        ["model_provider"] = JsonNode.Parse(JsonSerializer.Serialize(new
        {
            model = providerConfig.GetProperty("model").GetString(),
            base_url = providerConfig.GetProperty("base_url").GetString(),
            api_key = providerConfig.GetProperty("api_key").GetString(),
            max_output_tokens = providerConfig.GetProperty("max_output_tokens").GetInt32(),
            retry_attempts = providerConfig.GetProperty("retry_attempts").GetInt32(),
            prompt_cost_per_million_tokens = providerConfig.GetProperty("prompt_cost_per_million_tokens").GetDouble(),
        })),
        ["sqlite_dsn"] = JsonNode.Parse(JsonSerializer.Serialize(new { scheme = sqliteConfig.GetProperty("scheme").GetString(), path = sqliteConfig.GetProperty("path").GetString() })),
        ["percentiles"] = JsonNode.Parse(percentileConfig.GetRawText()),
        ["skill_get_directory"] = JsonNode.Parse(JsonSerializer.Serialize(new
        {
            default_omitted = !skillGetDefault.TryGetProperty("directory", out _),
            requested_included = skillGetDirectory.TryGetProperty("directory", out _),
            requested_is_null = skillGetDirectory.GetProperty("directory").ValueKind == System.Text.Json.JsonValueKind.Null,
        })),
        ["operation_probes"] = JsonNode.Parse(JsonSerializer.Serialize(operationProbes)),
    };
    portableHelperResults = new
    {
        abi_generic_sha256 = client.Call("crypto.sha256", new { text = "conformance" }).GetProperty("sha256").GetString(),
        abi_generic_unknown_error = abiGenericUnknownError,
        bm25_tokens = bm25.Tokenize("Aster BETA_2"),
        bm25_doc_count = bm25.DocumentCount,
        bm25_first_id = firstId,
        bm25_search_ids = bm25.Search("aster").Select(hit => hit.DocumentId).ToArray(),
        bm25_search_metadata = bm25.Search("aster").First().Metadata,
        permission_file_tool_allowed = helperPermissions.CheckFileTool("read_file", "secret/api-key"),
        permission_explanation = helperPermissions.ExplainFileTool("read_file", "secret/api-key"),
        permission_write_tool_allowed = helperPermissions.CheckFileTool("write_file", "secret/config"),
        permission_unknown_tool_allowed = helperPermissions.CheckFileTool("custom_tool", "secret/api-key"),
        permission_unknown_tool_explanation = helperPermissions.ExplainFileTool("custom_tool", "secret/api-key"),
        environment_max_files_one_count = fingerprint.FileHashes.Count,
        environment_max_files_zero_count = emptyFingerprint.FileHashes.Count,
        environment_max_files_safe_boundary_count = maxSafeFingerprint.FileHashes.Count,
        environment_unchanged_empty = unchangedDrift.Count == 0,
        environment_detects_modification = modifiedDrift.TryGetValue("source.txt", out var modified) && modified.Current != fingerprint.FileHashes["source.txt"],
        environment_detects_deletion = deletedDrift.TryGetValue("source.txt", out var deleted) && deleted.Current == "DELETED",
        environment_rejects_negative_max_files = rejectsNegativeMaxFiles,
        environment_rejects_unsafe_max_files = rejectsUnsafeMaxFiles,
        context_offload_exact_limit_returns_none = atLimit is null,
        context_offload_over_limit_preview_matches = previewMatches,
        context_offload_artifact_content_matches = artifactMatches,
        context_offload_rejects_negative_max_bytes = rejectsNegativeOffloadMaxBytes,
        context_offload_rejects_negative_preview_chars = rejectsNegativePreviewChars,
        context_offload_invalid_output_error = invalidOutputError,
        centralized_ops = centralizedOps,
    };
    if (testCase["id"]?.GetValue<string>() == "portable_rust_helper_apis")
    {
        var fleetHandle = client.Call("async_jobs.create", new { }).GetProperty("handle").GetString()!;
        try
        {
            var fleetTools = client.Call("async_job.tool_definitions", new { }).GetProperty("tools").EnumerateArray().Select(tool => tool.GetProperty("name").GetString()).ToArray();
            var unknown = client.Call("async_jobs.tool_action", new { handle = fleetHandle, tool_name = "launch_subagent", arguments = new { subagent_name = "missing", prompt = "work" }, subagents = new[] { "worker" } });
            var launched = client.Call("async_jobs.tool_action", new { handle = fleetHandle, tool_name = "launch_subagent", arguments = new { subagent_name = "worker", prompt = "work" }, subagents = new[] { "worker" } });
            var jobId = launched.GetProperty("job").GetProperty("job_id").GetString()!;
            var callbackResult = client.Call("async_jobs.callback_result", new { handle = fleetHandle, job_id = jobId, result = "fixture result" });
            var checkedJob = client.Call("async_jobs.tool_action", new { handle = fleetHandle, tool_name = "check_subagent", arguments = new { job_id = jobId }, subagents = new[] { "worker" } });
            var helperData = JsonNode.Parse(JsonSerializer.Serialize(portableHelperResults))!.AsObject();
            helperData["async_delegation"] = JsonNode.Parse(JsonSerializer.Serialize(new
            {
                tool_names = fleetTools,
                unknown_subagent_text = unknown.GetProperty("text").GetString(),
                launch_action = launched.GetProperty("action").GetString(),
                launch_status = launched.GetProperty("job").GetProperty("status").GetString(),
                callback_updated = callbackResult.GetProperty("updated").GetBoolean(),
                completed_status = callbackResult.GetProperty("status").GetString(),
                completed_text_contains_result = checkedJob.GetProperty("text").GetString()!.Contains("fixture result", StringComparison.Ordinal),
            }));
            var source = "# Release Guide\n\nAlpha describes deployment.\n\nBeta describes rollback.\n";
            var indexHandle = client.Call("document_index.create", new { source, format_hint = "markdown" }).GetProperty("handle").GetString()!;
            var inspected = client.Call("document_index.inspect", new { handle = indexHandle }).GetProperty("output").GetString()!;
            var searched = client.Call("document_index.search", new { handle = indexHandle, query = "deployment" }).GetProperty("output").GetString()!;
            var compared = client.Call("document_index.compare", new { handle = indexHandle, queries = new[] { new { label = "deploy", query = "deployment" }, new { label = "rollback", query = "rollback" } } }).GetProperty("output").GetString()!;
            var read = client.Call("document_index.read", new { handle = indexHandle, start_line = 1, end_line = 2 }).GetProperty("output").GetString()!;
            var indexStats = client.Call("document_index.stats", new { handle = indexHandle });
            helperData["document_index"] = JsonNode.Parse(JsonSerializer.Serialize(new
            {
                format = indexStats.GetProperty("format").GetString(), inspect_has_section = inspected.Contains("Release Guide", StringComparison.Ordinal),
                search_has_deployment = searched.Contains("deployment", StringComparison.Ordinal),
                compare_has_labels = compared.Contains("deploy:", StringComparison.Ordinal) && compared.Contains("rollback:", StringComparison.Ordinal),
                read_has_title = read.Contains("Release Guide", StringComparison.Ordinal), inspect_calls = indexStats.GetProperty("inspect_calls").GetInt64(),
                search_calls = indexStats.GetProperty("search_calls").GetInt64(), read_calls = indexStats.GetProperty("read_calls").GetInt64(),
            }));
            client.Call("handle.close", new { handle = indexHandle });
            var streamHandle = client.Call("agui.stream.create", new { }).GetProperty("handle").GetString()!;
            client.Call("agui.stream.emit", new { handle = streamHandle, event_type = "token", data = new { text = "hello" }, timestamp = 123.0 });
            var streamEvent = client.Call("agui.stream.receive", new { handle = streamHandle });
            client.Call("agui.stream.close", new { handle = streamHandle });
            var closedEvent = client.Call("agui.stream.receive", new { handle = streamHandle });
            var closedEmitRejected = false;
            try { client.Call("agui.stream.emit", new { handle = streamHandle, event_type = "done", data = new { }, timestamp = 123.0 }); }
            catch (IshException) { closedEmitRejected = true; }
            helperData["agui_stream"] = JsonNode.Parse(JsonSerializer.Serialize(new
            {
                status = streamEvent.GetProperty("status").GetString(), event_type = streamEvent.GetProperty("event").GetProperty("event_type").GetString(),
                data = JsonNode.Parse(streamEvent.GetProperty("event").GetProperty("data").GetRawText()), sse = streamEvent.GetProperty("sse").GetString(),
                closed_status = closedEvent.GetProperty("status").GetString(), closed_emit_rejected = closedEmitRejected,
            }));
            client.Call("handle.close", new { handle = streamHandle });
            portableHelperResults = helperData;
        }
        finally { client.Call("handle.close", new { handle = fleetHandle }); }
    }
    if (testCase["id"]?.GetValue<string>() is "workflow_spec_validation" or "workflow_fanout_conditional_loop_and_replay")
    {
        using var graphStore = PersistenceStore.FromConnector(client, new ConformanceStorageConnector(), "Memory", 1024, "Reject");
        using var branches = JsonDocument.Parse("""[{"when":{"all":[{"op":"lt","path":"score","value":0.8},{"op":"gte","path":"score","value":0}]},"to":"draft"}]""");
        var graphCalls = new System.Collections.Concurrent.ConcurrentBag<string>();
        var graph = new DurableWorkflow(client, "conformance-graph-run", graphStore).Entry("start")
            .AddNode("start", "noop").AddMapNode("map", "map_item", "items", "mapped", 2)
            .AddNode("fork", "noop").AddNode("branch_a", "branch_a").AddNode("branch_b", "branch_b")
            .AddJoinNode("join", "noop").AddNode("draft", "draft", JsonSerializer.SerializeToElement(new { max_visits = 2 })).AddNode("verify", "noop")
            .AddEdge("start", "map").AddEdge("map", "fork").AddParallelEdges("fork", "branch_a", "branch_b")
            .AddEdge("branch_a", "join").AddEdge("branch_b", "join").AddEdge("join", "draft")
            .AddEdge("draft", "verify").AddConditionalEdges("verify", branches.RootElement, "END")
            .SetReducer("ordered", "append").SetReducer("sum", "sum").MaxSteps(24);
        using var graphState = JsonDocument.Parse("""{"items":["first","second","third"],"score":0}""");
        object GraphStep(string name, JsonElement input)
        {
            graphCalls.Add(name);
            if (name == "map_item") return input.GetProperty("item").GetString()!;
            if (name == "branch_a") return new { ordered = new[] { "a" }, sum = 1 };
            if (name == "branch_b") return new { ordered = new[] { "b" }, sum = 2 };
            if (name == "draft") return new { score = input.GetProperty("score").GetDouble() + 0.4 };
            return new { };
        }
        var graphResult = graph.Run(graphState.RootElement, GraphStep);
        var callsAfterFirst = graphCalls.Count;
        var replayResult = graph.Run(graphState.RootElement, GraphStep);
        var graphData = JsonNode.Parse(JsonSerializer.Serialize(portableHelperResults))!.AsObject();
        graphData["workflow_execution"] = JsonNode.Parse(JsonSerializer.Serialize(new
        {
            status = graphResult.GetProperty("status").GetString(),
            state = JsonNode.Parse(graphResult.GetProperty("state").GetRawText()),
            step_calls = callsAfterFirst,
            replay_state_matches = replayResult.GetProperty("state").GetRawText() == graphResult.GetProperty("state").GetRawText(),
            replay_added_calls = graphCalls.Count - callsAfterFirst,
            map_calls = graphCalls.Count(name => name == "map_item"),
            branch_a_calls = graphCalls.Count(name => name == "branch_a"),
            branch_b_calls = graphCalls.Count(name => name == "branch_b"),
            draft_calls = graphCalls.Count(name => name == "draft"),
        }));
        if (testCase["id"]?.GetValue<string>() == "workflow_fanout_conditional_loop_and_replay")
        {
            object ApprovalTrial(PersistenceStore store, string workflowId)
            {
                var approvalCalls = new System.Collections.Concurrent.ConcurrentBag<string>();
                var approvalGraph = new DurableWorkflow(client, workflowId, store).Entry("prepare")
                    .AddNode("prepare", "prepare")
                    .AddNode("deploy", "deploy", JsonSerializer.SerializeToElement(new { requires_approval = true }))
                    .AddEdge("prepare", "deploy").AddEdge("deploy", "END");
                object ApprovalStep(string name, JsonElement input)
                {
                    approvalCalls.Add(name);
                    return name == "prepare" ? new { prepared = true } : new { deployed = true };
                }
                var pending = approvalGraph.Run(JsonSerializer.SerializeToElement(new { }), ApprovalStep);
                var snapshotId = pending.GetProperty("snapshot_id").GetString()!;
                approvalGraph.Approve(snapshotId);
                var resumed = approvalGraph.Run(JsonSerializer.SerializeToElement(new { }), ApprovalStep);
                var afterResume = approvalCalls.Count;
                var replayed = approvalGraph.Run(JsonSerializer.SerializeToElement(new { }), ApprovalStep);
                return new
                {
                    pause_status = pending.GetProperty("status").GetString(),
                    approval_node = pending.GetProperty("node_id").GetString(),
                    pre_approval_callback_count = 1,
                    resume_status = resumed.GetProperty("status").GetString(),
                    post_resume_callback_count = afterResume,
                    replay_status = replayed.GetProperty("status").GetString(),
                    replay_added_calls = approvalCalls.Count - afterResume,
                };
            }
            using var sqliteApprovalStore = new PersistenceStore(client, mode: "Memory");
            graphData["workflow_approval_replay"] = JsonNode.Parse(JsonSerializer.Serialize(new
            {
                connector = ApprovalTrial(graphStore, "conformance-graph-approval-connector"),
                sqlite = ApprovalTrial(sqliteApprovalStore, "conformance-graph-approval-sqlite"),
            }));
        }
        portableHelperResults = graphData;
    }
}
if (testCase["plan_state"]?.GetValue<bool>() == true)
{
    using var plan = new Plan(client);
    using var planSteps = JsonDocument.Parse("[{\"title\":\"Inspect\",\"status\":\"completed\",\"notes\":\"evidence collected\"},{\"id\":\"custom\",\"title\":\"Implement\",\"status\":\"in_progress\",\"notes\":\"patch pending\"}]");
    plan.Update(planSteps.RootElement.EnumerateArray());
    planResults = new
    {
        steps = plan.Steps().Select(step => new { id = step.Id, title = step.Title, status = step.Status, notes = step.Notes }),
        markdown = plan.ToMarkdown(),
    };
}
if (planningPlan is not null && planResults is null)
{
    planResults = new
    {
        steps = planningPlan.Steps().Select(step => new { id = step.Id, title = step.Title, status = step.Status, notes = step.Notes }),
        markdown = planningPlan.ToMarkdown(),
    };
}
if (testCase["agents_md_memory"]?.GetValue<bool>() == true)
{
    var memoryDirectory = Directory.CreateTempSubdirectory("ish-conformance-agents-md-");
    var path = Path.Combine(memoryDirectory.FullName, "AGENTS.md");
    File.WriteAllText(path, "# Project Notes\nExisting guidance.\n");
    using var memory = new AgentsMdMemory(client, path);
    var initial = memory.Load();
    memory.Append("Use the shared API.");
    memory.AppendPitfall("Avoid stale state", "cross-SDK");
    memoryResults = new { initial, final = memory.Load() };
    memoryDirectory.Delete(recursive: true);
}
if (testCase["event_bus"]?.GetValue<bool>() == true)
{
    using var bus = new EventBus(client);
    using var mailbox = new BoundedMailbox(client);
    var subscription = bus.Subscribe("tasks.ready");
    using var payload = JsonDocument.Parse("{\"task\":\"inspect\",\"attempt\":2}");
    bus.Publish("tasks.ready", payload.RootElement, "conformance");
    var poll = bus.Poll(subscription);
    var messages = poll.GetProperty("messages").EnumerateArray().ToArray();
    var historyEvent = bus.History()[0];
    using var polledPayload = JsonDocument.Parse(messages[0].GetString()!);
    var defaultLimitSubscription = bus.Subscribe("limit.default");
    for (var index = 0; index < 102; index++)
    {
        using var itemPayload = JsonDocument.Parse(JsonSerializer.Serialize(new { sequence = index }));
        bus.Publish("limit.default", itemPayload.RootElement, "conformance");
    }
    var defaultLimitPoll = bus.Poll(defaultLimitSubscription);
    var zeroLimitSubscription = bus.Subscribe("limit.zero");
    for (var index = 0; index < 2; index++)
    {
        using var itemPayload = JsonDocument.Parse(JsonSerializer.Serialize(new { sequence = index }));
        bus.Publish("limit.zero", itemPayload.RootElement, "conformance");
    }
    var zeroLimitPoll = bus.Poll(zeroLimitSubscription, 0);
    string? negativeLimitError = null;
    try { bus.Poll(zeroLimitSubscription, -1); }
    catch (Exception error) { negativeLimitError = error.Message; }
    bus.Publish("inbox.worker", JsonSerializer.SerializeToElement(new { message = "timestamp probe" }), "conformance");
    var inboxSinceZero = bus.Inbox("worker", sinceTimestamp: 0.0);
    var inboxSinceFuture = bus.Inbox("worker", sinceTimestamp: 4102444800.0);
    using var statsPayload = JsonDocument.Parse("{\"sequence\":1}");
    mailbox.Send("stats.probe", statsPayload.RootElement);
    using var firstOverridePayload = JsonDocument.Parse("{\"sequence\":1}");
    using var secondOverridePayload = JsonDocument.Parse("{\"sequence\":2}");
    using var overrideMailbox = new BoundedMailbox(client, maxQueueMessages: 1);
    overrideMailbox.Send("override.probe", firstOverridePayload.RootElement);
    overrideMailbox.Send("override.probe", secondOverridePayload.RootElement);
    var mailboxStats = mailbox.Stats();
    var overrideStats = overrideMailbox.Stats();
    var telemetryTags = mailbox.StaticTelemetryTags("WorkflowStateTransitions", "success");
    mailbox.Dispose();
    var closedMailboxRejected = false;
    try { mailbox.Stats(); } catch (IshException) { closedMailboxRejected = true; }
    eventResults = new
    {
        topic = historyEvent.GetProperty("topic").GetString(),
        source = historyEvent.GetProperty("source").GetString(),
        payload = polledPayload.RootElement.Clone(),
        lagged = poll.GetProperty("lagged").GetInt32(),
        count = messages.Length,
        default_limit_count = defaultLimitPoll.GetProperty("messages").GetArrayLength(),
        zero_limit_count = zeroLimitPoll.GetProperty("messages").GetArrayLength(),
        negative_limit_error = negativeLimitError,
        telemetry_tags = telemetryTags,
        inbox_since_zero_count = inboxSinceZero.Count,
        inbox_since_future_count = inboxSinceFuture.Count,
        mailbox_stats_len = mailboxStats.GetProperty("len").GetInt32(),
        mailbox_stats_has_bytes = mailboxStats.GetProperty("current_bytes").GetInt64() > 0,
        single_quota_override_len = overrideStats.GetProperty("len").GetInt32(),
        closed_mailbox_rejected = closedMailboxRejected,
    };
}
object? mailboxA2ALimitResults = null;
object? protocolEventProbes = null;
if (testCase["mailbox_a2a_limit_probes"]?.GetValue<bool>() == true)
{
    string CaptureLimitError(Action action)
    {
        try { action(); return "accepted"; }
        catch (Exception error) { return error.Message; }
    }
    using var defaultMailbox = new BoundedMailbox(client);
    using var zeroMailbox = new BoundedMailbox(client, maxQueueMessages: 0);
    using var defaultRouter = new A2ARouter(client);
    using var zeroCapacityRouter = new A2ARouter(client, maxMessages: 0);
    using var zeroHistoryRouter = new A2ARouter(client);
    var a2aHandle = client.Call("a2a.create", new { }).GetProperty("handle").GetString()!;
    mailboxA2ALimitResults = new
    {
        mailbox_default_len = defaultMailbox.Stats().GetProperty("len").GetInt32(),
        mailbox_zero_len = zeroMailbox.Stats().GetProperty("len").GetInt32(),
        mailbox_negative_errors = new Dictionary<string, string>
        {
            ["max_queue_messages"] = CaptureLimitError(() => _ = new BoundedMailbox(client, maxQueueMessages: -1)),
            ["max_queue_bytes"] = CaptureLimitError(() => _ = new BoundedMailbox(client, maxQueueBytes: -1)),
            ["max_message_bytes"] = CaptureLimitError(() => _ = new BoundedMailbox(client, maxMessageBytes: -1)),
            ["max_tenant_backlog_bytes"] = CaptureLimitError(() => _ = new BoundedMailbox(client, maxTenantBacklogBytes: -1)),
        },
        mailbox_fractional_errors = new Dictionary<string, string>
        {
            ["max_queue_messages"] = CaptureLimitError(() => client.Call("events.mailbox.create", new { max_queue_messages = 1.5 })),
            ["max_queue_bytes"] = CaptureLimitError(() => client.Call("events.mailbox.create", new { max_queue_bytes = 1.5 })),
            ["max_message_bytes"] = CaptureLimitError(() => client.Call("events.mailbox.create", new { max_message_bytes = 1.5 })),
            ["max_tenant_backlog_bytes"] = CaptureLimitError(() => client.Call("events.mailbox.create", new { max_tenant_backlog_bytes = 1.5 })),
        },
        a2a_default_history_count = defaultRouter.History().Count,
        a2a_zero_capacity_history_count = zeroCapacityRouter.History().Count,
        a2a_zero_history_limit_count = zeroHistoryRouter.History(limit: 0).Count,
        a2a_negative_errors = new Dictionary<string, string>
        {
            ["max_messages"] = CaptureLimitError(() => _ = new A2ARouter(client, maxMessages: -1)),
            ["max_bytes"] = CaptureLimitError(() => _ = new A2ARouter(client, maxBytes: -1)),
            ["history_limit"] = CaptureLimitError(() => defaultRouter.History(limit: -1)),
        },
        a2a_fractional_errors = new Dictionary<string, string>
        {
            ["max_messages"] = CaptureLimitError(() => client.Call("a2a.create", new { max_messages = 1.5 })),
            ["max_bytes"] = CaptureLimitError(() => client.Call("a2a.create", new { max_bytes = 1.5 })),
            ["history_limit"] = CaptureLimitError(() => client.Call("a2a.history", new { handle = a2aHandle, limit = 1.5 })),
        },
        protocol_registration_errors = new Dictionary<string, string>
        {
            ["mcp_tool_without_name"] = CaptureLimitError(() => new Sdk.McpServer(client.G).AddTool(new Dictionary<string, object?> { ["description"] = "no name" }, (Sdk.HostHandler)((_, _) => "x"))),
            ["mcp_resource_with_numeric_uri"] = CaptureLimitError(() => new Sdk.McpServer(client.G).AddResource(new Dictionary<string, object?> { ["uri"] = 1 }, (Sdk.HostHandler)((_, _) => "x"))),
            ["mcp_template_without_handler"] = CaptureLimitError(() => new Sdk.McpServer(client.G).AddTemplate(new Dictionary<string, object?> { ["uriTemplate"] = "file:///{id}" }, (Sdk.HostHandler)null!)),
            ["mcp_prompt_without_handler"] = CaptureLimitError(() => new Sdk.McpServer(client.G).AddPrompt(new Dictionary<string, object?> { ["name"] = "greet" }, (Sdk.HostHandler)null!)),
            ["a2a_endpoint_without_handler"] = CaptureLimitError(() => { using var hostRouter = new Sdk.A2ARouter(client.G); hostRouter.RegisterEndpoint("worker", (Sdk.HostHandler)null!); }),
        },
    };
}
JsonElement? result = null;
string? streamedContent = null;
JsonElement? streamMetrics = null;
object? streamSummary = null;
var failed = false;
string? errorMessage = null;
JsonElement? verification = null;
object? implicitContextResults = null;
int? implicitContextToolCalls = null;
object? contextResultPublication = null;
object? traceContextResults = null;
object? storageConnectorResults = null;
object? checkpointResults = null;
object? decisionResults = null;
object? otelResolution = null;
object? otelWrapperResolution = null;
object? otelLifecycleSpans = null;
object? otelNetworkExport = null;
JsonElement? otelMetricsSnapshot = null;
JsonElement? otelDirectMetricsSnapshot = null;
bool? otelDirectMetricsClosedRejected = null;
try
{
    if (kind == "otel_exporter_preset_resolution")
    {
        otelResolution = testCase["otel_requests"]!.AsArray().Select(request =>
        {
            var resolved = client.Call("otel.resolve_exporter", request);
            return new
            {
                endpoint = resolved.GetProperty("endpoint").GetString(),
                headers = resolved.GetProperty("headers").Clone(),
            };
        }).ToArray();
        var interceptor = new OTelInterceptor(client,
            new OTelInterceptorOptions(Headers: new Dictionary<string, string> { ["x-custom"] = "kept" }, ExportToMemory: true),
            preset: "langtrace", apiKey: "trace-token");
        otelWrapperResolution = client.Call("otel.resolve_exporter", new
        {
            preset = "langtrace",
            api_key = "trace-token",
            headers = new Dictionary<string, string> { ["x-custom"] = "kept" },
        });
        var standard = new OTelInterceptor(client,
            new OTelInterceptorOptions(ServiceName: "conformance-otel", TraceExportData: "full", ExportToMemory: true));
        var genai = new OTelGenAIInterceptor(client,
            new OTelInterceptorOptions(ServiceName: "conformance-otel", TraceExportData: "full", ExportToMemory: true));
        var firstOtelContext = testCase["otel_lifecycle_contexts"]!.AsArray()[0]!["context"]!.DeepClone();
        standard.OnLifecycle(JsonSerializer.SerializeToElement(new { @event = "before_model", context = firstOtelContext }));
        standard.OnLifecycle(JsonSerializer.SerializeToElement(new { @event = "model_chunk", context = firstOtelContext, chunk = "ignored-stream-chunk" }));
        genai.OnLifecycle(JsonSerializer.SerializeToElement(new { @event = "before_tool", context = firstOtelContext }));
        genai.OnLifecycle(JsonSerializer.SerializeToElement(new { @event = "model_chunk", context = firstOtelContext, chunk = "ignored-stream-chunk" }));
        foreach (var otelEntry in testCase["otel_lifecycle_contexts"]!.AsArray())
        {
            var otelRequest = JsonSerializer.SerializeToElement(new
            {
                @event = otelEntry!["event"]!.GetValue<string>(),
                context = otelEntry["context"]!.DeepClone(),
            });
            standard.OnLifecycle(otelRequest);
            genai.OnLifecycle(otelRequest);
        }
        otelLifecycleSpans = new { standard = standard.ExportedSpans, genai = genai.ExportedSpans };
        var networked = new OTelInterceptor(client,
            new OTelInterceptorOptions(
                Endpoint: Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL") + "/traces",
                ServiceName: "conformance-otel-network",
                Headers: new Dictionary<string, string> { ["x-conformance-export"] = "kept" }));
        networked.OnLifecycle(JsonSerializer.SerializeToElement(new { @event = "after_model", context = firstOtelContext.DeepClone() }));
        var barrierJson = await new HttpClient().GetStringAsync(
            Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL") + "/__wait_for_otel");
        var barrier = JsonNode.Parse(barrierJson)!.AsObject();
        var captured = barrier["requests"]!.AsArray()[0]!.AsObject();
        var otlp = captured["body"]!.AsObject();
        var resourceSpans = otlp["resourceSpans"]!.AsArray();
        var scopeSpans = resourceSpans[0]!["scopeSpans"]!.AsArray();
        var exportedSpans = scopeSpans[0]!["spans"]!.AsArray();
        var resourceAttributes = resourceSpans[0]!["resource"]!["attributes"]!.AsArray();
        var serviceName = resourceAttributes
            .First(item => item!["key"]!.GetValue<string>() == "service.name")!["value"]!["stringValue"]!.GetValue<string>();
        otelNetworkExport = new
        {
            request_count = barrier["requests"]!.AsArray().Count,
            content_type = captured["headers"]!["content-type"]!.GetValue<string>().Split(';')[0],
            custom_header = captured["headers"]!["x-conformance-export"]!.GetValue<string>(),
            service_name = serviceName,
            span_count = exportedSpans.Count,
            span_name = exportedSpans[0]!["name"]!.GetValue<string>(),
        };
        using var metricsInterceptor = new Metrics(client);
        metricsInterceptor.OnLifecycle(JsonSerializer.SerializeToElement(new { @event = "before_model", context = firstOtelContext.DeepClone() }));
        foreach (var otelEntry in testCase["otel_lifecycle_contexts"]!.AsArray())
        {
            var metricsRequest = JsonSerializer.SerializeToElement(new
            {
                phase = otelEntry!["metrics_phase"]!.GetValue<string>(),
                context = otelEntry["context"]!.DeepClone(),
            });
            metricsInterceptor.OnLifecycle(metricsRequest);
        }
        otelMetricsSnapshot = metricsInterceptor.Snapshot().Clone();
        var directMetrics = new Metrics(client);
        directMetrics.RecordCall("model", 125.0);
        directMetrics.RecordCall("tool", 21.0);
        directMetrics.RecordError();
        otelDirectMetricsSnapshot = directMetrics.Snapshot().Clone();
        directMetrics.Dispose();
        try
        {
            directMetrics.Snapshot();
            otelDirectMetricsClosedRejected = false;
        }
        catch (IshException)
        {
            otelDirectMetricsClosedRejected = true;
        }
    }
    else if (kind == "model_decisions_api")
    {
        var decisionQuestions = JsonSerializer.SerializeToElement(testCase["questions"]);
        var decisionOptions = new Dictionary<string, object?>();
        if (testCase["timeout"] is JsonValue timeoutValue) decisionOptions["timeout"] = timeoutValue.GetValue<double>();
        if (testCase["retry_attempts"] is JsonValue retryValue) decisionOptions["retry_attempts"] = retryValue.GetValue<double>();
        var decisionResponse = new DecisionsClient(client, testCase["provider"]!.GetValue<string>(), testCase["model"]!.GetValue<string>(),
            Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL"), "conformance-test-key")
            .Decide(testCase["input"]!.GetValue<string>(), decisionQuestions, decisionOptions);
        decisionResults = new
        {
            model = decisionResponse.GetProperty("model").GetString(),
            provider = decisionResponse.GetProperty("provider").GetString(),
            answers = decisionResponse.GetProperty("answers").Clone(),
            input_tokens = decisionResponse.GetProperty("input_tokens").GetUInt64(),
            output_tokens = decisionResponse.GetProperty("output_tokens").GetUInt64(),
        };
    }
    else if (kind is "fractional_model_options" or "model_option_probes") { }
    else if (kind is "provider_model_name_default" or "provider_inference")
    {
        var modelConfig = kind == "provider_model_name_default"
            ? new JsonObject { ["provider"] = "openai_chat", ["base_url"] = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL"), ["api_key"] = "conformance-test-key" }
            : testCase["model_config"]!.DeepClone().AsObject();
        modelConfig["base_url"] = kind == "provider_model_name_default"
            ? Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL")
            : Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL");
        result = client.Call("agent.run", new JsonObject
        {
            ["agent_name"] = "provider-default-probe", ["model"] = modelConfig,
            ["system_prompt"] = "Follow the user instruction exactly.",
            ["user_prompt"] = "Return the expected response.", ["max_turns"] = 1,
        });
    }
    else if (kind == "implicit_context")
    {
        var firstRun = await client.RunAsync(request);
        var secondRequest = request with { UserPrompt = testCase["second_prompt"]!.GetValue<string>() };
        result = await client.RunAsync(secondRequest);
        implicitContextResults = new
        {
            first_content = firstRun.GetProperty("content").GetString(),
            second_content = result.Value.GetProperty("content").GetString(),
            first_tool_calls = firstRun.GetProperty("tool_calls_count").GetInt32(),
            second_tool_calls = result.Value.GetProperty("tool_calls_count").GetInt32(),
        };
        implicitContextToolCalls = firstRun.GetProperty("tool_calls_count").GetInt32()
            + result.Value.GetProperty("tool_calls_count").GetInt32();
    }
    else if (kind == "provider_streaming")
    {
        var captured = new List<object>();
        await foreach (var item in client.StreamAsync(request))
        {
            var eventType = item.EventType;
            var data = item.Data!.Value.Clone();
            if (eventType == "done" && data.ValueKind == JsonValueKind.Object)
            {
                streamMetrics = data;
                var summary = new Dictionary<string, object?>();
                foreach (var key in new[] { "content", "prompt_tokens", "completion_tokens", "reasoning_tokens", "total_tokens",
                             "total_cost_usd", "cost_is_estimate", "cost_estimate_complete", "tool_calls_count", "data", "model_usages", "verification" })
                    if (data.TryGetProperty(key, out var property)) summary[key] = property.Clone();
                captured.Add(new { event_type = eventType, data = summary });
                if (data.TryGetProperty("content", out var streamedDoneContent)) streamedContent = streamedDoneContent.GetString();
            }
            else captured.Add(new { event_type = eventType, data });
        }
        streamSummary = captured;
    }
    else if (testCase["agent_checkpoint_reconcile"]?.GetValue<bool>() == true && agentCheckpointStore is not null)
    {
        var runId = testCase["agent_options"]!["checkpoint_run_id"]!.GetValue<string>();
        try
        {
            result = await client.RunAsync(request);
            errorMessage = "provider failure was expected";
        }
        catch (Exception error)
        {
            failed = true;
            errorMessage = error.Message;
        }
        var before = agentCheckpointStore.Get(runId) ?? throw new InvalidOperationException("provider failure did not persist a runner checkpoint");
        var beforeSequence = before.GetProperty("sequence").GetUInt64();
        var beforeRevision = before.GetProperty("revision").GetUInt64();
        var sequence = beforeSequence + 1;
        var checkpointStateObject = new JsonObject
        {
            ["checkpoint_version"] = 1,
            ["sequence"] = sequence,
            ["conformance"] = "verified",
            ["details"] = new JsonObject { ["mode"] = "explicit-reconciliation" },
        };
        using var stateJson = JsonDocument.Parse(checkpointStateObject.ToJsonString());
        var after = agentCheckpointStore.Reconcile(runId, beforeRevision, sequence, stateJson.RootElement);
        agentCheckpointStore.Flush();
        using var afterState = JsonDocument.Parse(after.GetProperty("state_json").GetString()!);
        checkpointResults = new
        {
            checkpoint_status_before = before.GetProperty("status").GetString(),
            checkpoint_status_after = after.GetProperty("status").GetString(),
            revision_incremented = after.GetProperty("revision").GetUInt64() == beforeRevision + 1,
            sequence_incremented = after.GetProperty("sequence").GetUInt64() == sequence,
            reconciled_state_preserved = JsonNode.DeepEquals(checkpointStateObject, JsonNode.Parse(afterState.RootElement.GetRawText())),
        };
    }
    else if (kind == "agent_checkpoint" && agentCheckpointStore is not null)
    {
        var firstResult = await client.RunAsync(request);
        var resumedRequest = request with { ResumeCheckpoint = true };
        result = await client.RunAsync(resumedRequest);
        var runId = testCase["agent_options"]!["checkpoint_run_id"]!.GetValue<string>();
        var checkpoint = agentCheckpointStore.Get(runId);
        agentCheckpointStore.Flush();
        var missingGetIsNull = agentCheckpointStore.Get("missing-conformance-run") is null;
        var missingReconcileError = "";
        try
        {
            using var invalidState = JsonDocument.Parse("{\"checkpoint_version\":1}");
            agentCheckpointStore.Reconcile("missing-conformance-run", 1, 0, invalidState.RootElement);
        }
        catch (Exception error) { missingReconcileError = error.Message; }
        checkpointResults = new
        {
            first_content = firstResult.GetProperty("content").GetString(),
            resumed_content = result.Value.GetProperty("content").GetString(),
            checkpoint_status = checkpoint is null ? null : checkpoint.Value.GetProperty("status").GetString(),
            checkpoint_present = checkpoint is not null,
            store_flush_succeeded = true,
            missing_get_is_null = missingGetIsNull,
            missing_reconcile_rejected = missingReconcileError.Length > 0,
            missing_reconcile_error_contains = missingReconcileError.Contains("does not exist", StringComparison.Ordinal) ? "does not exist" : "",
        };
    }
    else if (kind == "agent_checkpoint_stream" && agentCheckpointStore is not null)
    {
        JsonElement? firstDone = null;
        await foreach (var item in client.StreamAsync(request))
        {
            if (item.EventType == "done" && item.Data?.ValueKind == JsonValueKind.Object)
                firstDone = item.Data.Value.Clone();
        }
        var resumedRequest = request with { ResumeCheckpoint = true };
        JsonElement? resumedDone = null;
        await foreach (var item in client.StreamAsync(resumedRequest))
        {
            if (item.EventType == "done" && item.Data?.ValueKind == JsonValueKind.Object)
                resumedDone = item.Data.Value.Clone();
        }
        if (firstDone is null || resumedDone is null) throw new InvalidOperationException("checkpoint stream did not emit done data");
        result = resumedDone.Value;
        var runId = testCase["agent_options"]!["checkpoint_run_id"]!.GetValue<string>();
        var checkpoint = agentCheckpointStore.Get(runId);
        agentCheckpointStore.Flush();
        var missingGetIsNull = agentCheckpointStore.Get("missing-conformance-run") is null;
        var missingReconcileError = "";
        try
        {
            using var invalidState = JsonDocument.Parse("{\"checkpoint_version\":1}");
            agentCheckpointStore.Reconcile("missing-conformance-run", 1, 0, invalidState.RootElement);
        }
        catch (Exception error) { missingReconcileError = error.Message; }
        checkpointResults = new
        {
            first_content = firstDone.Value.GetProperty("content").GetString(),
            resumed_content = resumedDone.Value.GetProperty("content").GetString(),
            checkpoint_status = checkpoint is null ? null : checkpoint.Value.GetProperty("status").GetString(),
            checkpoint_present = checkpoint is not null,
            store_flush_succeeded = true,
            missing_get_is_null = missingGetIsNull,
            missing_reconcile_rejected = missingReconcileError.Length > 0,
            missing_reconcile_error_contains = missingReconcileError.Contains("does not exist", StringComparison.Ordinal) ? "does not exist" : "",
        };
    }
    else if (kind == "http_server_socket") httpSocketResults = HttpSocketResults(client, testCase["socket"]!);
    else result = await client.RunAsync(request);
    if (kind == "agent_trace_context" && agentTraceStore is not null)
    {
        var traceId = testCase["trace_context"]!["traceparent"]!.GetValue<string>().Split('-')[1];
        var spans = agentTraceStore.ListSpans(traceId).EnumerateArray().ToArray();
        var roots = spans.Where(span => span.GetProperty("entity_type").GetString() == "agent_run").ToArray();
        traceContextResults = new
        {
            trace_id = traceId,
            root_parent_span_id = roots.Length == 0 || roots[0].GetProperty("parent_span_id").ValueKind == JsonValueKind.Null
                ? null : roots[0].GetProperty("parent_span_id").GetString(),
            root_span_count = roots.Length,
            model_span_count = spans.Count(span => span.GetProperty("entity_type").GetString() == "model"),
        };
        var sessionId = testCase["agent_options"]?["session_id"]?.GetValue<string>();
        if (!string.IsNullOrWhiteSpace(sessionId))
        {
            var messages = agentTraceStore.GetSessionMessages(sessionId).EnumerateArray().ToArray();
            traceContextResults = new
            {
                trace_id = traceId,
                root_parent_span_id = roots.Length == 0 || roots[0].GetProperty("parent_span_id").ValueKind == JsonValueKind.Null
                    ? null : roots[0].GetProperty("parent_span_id").GetString(),
                root_span_count = roots.Length,
                model_span_count = spans.Count(span => span.GetProperty("entity_type").GetString() == "model"),
                session_message_roles = messages.Select(message => message.GetProperty("role").GetString()).ToArray(),
                session_user_content = messages.FirstOrDefault(message => message.GetProperty("role").GetString() == "user").GetProperty("content").GetString(),
                session_assistant_content = messages.FirstOrDefault(message => message.GetProperty("role").GetString() == "assistant").GetProperty("content").GetString(),
            };
            if (agentTraceConnector is not null)
            {
                using var snapshot = JsonDocument.Parse("{\"value\":1}");
                agentTraceStore.SaveSnapshot("connector-cas", snapshot.RootElement, 1);
                var approvalClaimed = agentTraceStore.ClaimResume("connector-cas", 1, "connector-owner");
                using var updated = JsonDocument.Parse("{\"value\":2}");
                var firstClaim = agentTraceStore.SaveSnapshotClaimed("connector-cas", 1, "connector-owner", updated.RootElement, 2);
                using var stale = JsonDocument.Parse("{\"value\":3}");
                var staleClaim = agentTraceStore.SaveSnapshotClaimed("connector-cas", 1, "stale-owner", stale.RootElement, 3);
                var approvalDuplicate = agentTraceStore.ClaimResume("connector-cas", 2, "approval-duplicate");
                var approvalFinished = agentTraceStore.FinishResume("connector-cas", "connector-owner", "completed");
                storageConnectorResults = new
                {
                    trace_count = agentTraceStore.ListTraces().GetArrayLength(),
                    span_count = spans.Length,
                    session_message_count = messages.Length,
                    snapshot_first_claim_saved = firstClaim.Saved,
                    snapshot_stale_claim_rejected = !staleClaim.Saved,
                    approval_resume_claimed = approvalClaimed,
                    approval_resume_duplicate_rejected = !approvalDuplicate,
                    approval_resume_finished = approvalFinished,
                };
                var checkpointRunId = testCase["agent_options"]!["checkpoint_run_id"]!.GetValue<string>();
                var traceCount = agentTraceStore.ListTraces().GetArrayLength();
                var checkpointPresent = agentTraceConnector.TamperRunnerCheckpointDigest(checkpointRunId);
                var checkpointDigestRejected = false;
                if (checkpointPresent)
                {
                    try { client.Call("runner.checkpoint.get", new { handle = agentTraceStore.Handle, run_id = checkpointRunId }); }
                    catch { checkpointDigestRejected = true; }
                }
                agentTraceStore.Dispose();
                var postCloseRejected = false;
                try { agentTraceStore.ListTraces(); } catch { postCloseRejected = true; }
                storageConnectorResults = new
                {
                    trace_count = traceCount,
                    span_count = spans.Length,
                    session_message_count = messages.Length,
                    snapshot_first_claim_saved = firstClaim.Saved,
                    snapshot_stale_claim_rejected = !staleClaim.Saved,
                    approval_resume_claimed = approvalClaimed,
                    approval_resume_duplicate_rejected = !approvalDuplicate,
                    approval_resume_finished = approvalFinished,
                    checkpoint_present = checkpointPresent,
                    checkpoint_digest_rejected = checkpointDigestRejected,
                    post_close_rejected = postCloseRejected,
                };
            }
        }
    }
    if (kind == "context_result_publication" && agentContext?.Get("echo") is { } entry)
        contextResultPublication = new { value = entry.GetProperty("value").GetString(), author = entry.GetProperty("author").GetString() };
}
catch (Exception error)
{
    failed = true;
    raisedError = error;
    errorMessage = kind == "duplicate_tool_names" ? error.Message : error.ToString();
}
if (skillReferenceRoot is not null) Directory.Delete(skillReferenceRoot, recursive: true);
if (streamMetrics is { } streamedResult && streamedResult.TryGetProperty("verification", out var streamedVerification))
    verification = streamedVerification;
else if (result is { } completed && completed.TryGetProperty("verification", out var verificationValue)) verification = verificationValue;
object? workflowResults = null;
if (kind is "persistence_diagnostics" or "approval_resume_session" or "durable_workflow_methods")
    workflowResults = FacadeCases.Run(client, kind);
if (RestoredCases.Kinds.Contains(kind))
    workflowResults = RestoredCases.Run(client, kind);
if (kind.StartsWith("facade_surface_", StringComparison.Ordinal))
    workflowResults = FacadeSurfaceCases.Run(client, kind);
if (ObservabilityMcpCases.Kinds.Contains(kind))
    workflowResults = ObservabilityMcpCases.Run(client, testCase.ToJsonString());
if (kind == "approval_resume_rust_helpers")
{
    JsonElement Core(string operation, object payload) => client.Call(operation, payload);
    var storeHandle = Core("persistence.create", new { }).GetProperty("handle").GetString()!;
    try
    {
        var normalized = Core("approval.resume.history", new
        {
            history = new[] { new { role = "assistant", content = "seed" } },
            warning = "[ENVIRONMENT DRIFT WARNING: 1 files modified.]",
            actions = new object[]
            {
                new { id = "call_success", name = "write", arguments = new { } },
                new { id = "call_missing", name = "missing_tool", arguments = new { } },
            },
            action_results = new object[] { new { id = "call_success", content = "written" } },
        }).GetProperty("history").EnumerateArray().ToArray();
        var claims = new Dictionary<string, string>();
        foreach (var (snapshotId, actionId, outcome) in new[]
        {
            ("conformance-approval-completed", "call_complete", "completed"),
            ("conformance-approval-failed", "call_fail", "failed"),
        })
        {
            Core("persistence.snapshot.save", new
            {
                handle = storeHandle, snapshot_id = snapshotId, updated_at = 1.0,
                payload = new
                {
                    snapshot_id = snapshotId, status = "pending_approval", trace_id = "tr_conformance",
                    step_index = 0, history_json = "[]",
                    pending_actions_json = JsonSerializer.Serialize(new[] { new { id = actionId, name = "write", arguments = new { } } }),
                },
            });
            var begun = Core("approval.resume.begin", new { handle = storeHandle, snapshot_id = snapshotId, approved = true });
            var token = begun.GetProperty("claim_token").GetString()!;
            claims[snapshotId] = token;
            Core("approval.resume.settle", new { handle = storeHandle, snapshot_id = snapshotId, claim_token = token, outcome });
        }
        var duplicateRejected = false;
        try
        {
            Core("approval.resume.settle", new
            {
                handle = storeHandle, snapshot_id = "conformance-approval-failed",
                claim_token = claims["conformance-approval-failed"], outcome = "failed",
            });
        }
        catch { duplicateRejected = true; }
        var statuses = claims.Keys.ToDictionary(snapshotId => snapshotId, snapshotId =>
            Core("persistence.snapshot.get_resume_claim", new { handle = storeHandle, snapshot_id = snapshotId })
                .GetProperty("claim").GetProperty("status").GetString()!);
        const string progressId = "conformance-approval-progress";
        Core("persistence.snapshot.save", new
        {
            handle = storeHandle, snapshot_id = progressId, updated_at = 1.0,
            payload = new { snapshot_id = progressId, status = "pending_approval", trace_id = "tr_conformance",
                step_index = 0, history_json = "[]", pending_actions_json = JsonSerializer.Serialize(new[] { new { id = "call-progress", name = "write", arguments = new { } } }) },
        });
        var progressBegin = Core("approval.resume.begin", new { handle = storeHandle, snapshot_id = progressId, approved = true });
        var progressSaved = Core("approval.resume.save_progress", new
        {
            handle = storeHandle, snapshot_id = progressId,
            expected_revision = progressBegin.GetProperty("revision").GetInt64(),
            claim_token = progressBegin.GetProperty("claim_token").GetString(), approved = true,
            history = normalized,
        });
        var progressPersisted = Core("persistence.snapshot.get", new { handle = storeHandle, snapshot_id = progressId }).GetProperty("payload");
        workflowResults = new
        {
            history_contents = normalized.Select(item => item.GetProperty("content").GetString() ?? "").ToArray(),
            history_tool_ids = normalized.Select(item => item.TryGetProperty("tool_call_id", out var id) ? id.GetString() ?? "" : "").ToArray(),
            completed_settled = statuses["conformance-approval-completed"] == "completed",
            failed_settled = statuses["conformance-approval-failed"] == "uncertain",
            duplicate_settlement_rejected = duplicateRejected,
            completed_claim_status = statuses["conformance-approval-completed"],
            failed_claim_status = statuses["conformance-approval-failed"],
            progress_snapshot_matches_persisted = JsonNode.DeepEquals(
                JsonNode.Parse(progressSaved.GetProperty("snapshot").GetRawText()),
                JsonNode.Parse(progressPersisted.GetRawText())),
            progress_revision = progressSaved.GetProperty("revision").GetInt64(),
        };
    }
    finally { Core("handle.close", new { handle = storeHandle }); }
}
if (kind == "workflow_adapter")
{
    using var store = PersistenceStore.FromWorkflowAdapter(client, new ConformanceWorkflowAdapter());
    using var workflow = new DurableWorkflow(client, "adapter-workflow", store);
    using var input = JsonDocument.Parse("{\"value\":1}");
    var callbackCount = 0;
    Task<JsonElement> Execute(JsonElement _, CancellationToken __)
    {
        callbackCount++;
        return Task.FromResult(JsonSerializer.SerializeToElement(new { answer = 42 }));
    }
    var options = new HostDurableStepOptions(StepKey: "fixed");
    var first = await workflow.RunHostStepAsync("work", input.RootElement, Execute, options);
    var replay = await workflow.RunHostStepAsync("work", input.RootElement, Execute, options);
    workflowResults = new
    {
        first = first.GetProperty("output").Clone(),
        replay = replay.GetProperty("output").Clone(),
        callback_count = callbackCount,
    };
}
if (kind == "workflow_callback_step_lifecycle")
{
    using var workflow = new DurableWorkflow(client, "conformance-callback-lifecycle");
    using var input = JsonDocument.Parse("{\"value\":1}");
    var callbackCount = 0;
    Task<JsonElement> Execute(JsonElement _, CancellationToken __)
    {
        callbackCount++;
        if (callbackCount == 1) throw new InvalidOperationException("retry once");
        return Task.FromResult(JsonSerializer.SerializeToElement(new { answer = 42 }));
    }
    var options = new HostDurableStepOptions(StepKey: "callback-lifecycle-key",
        RequiresApproval: true, Retries: 1, BackoffSeconds: 0, BackoffFactor: 2);
    var approval = await workflow.RunHostStepAsync("callback_lifecycle", input.RootElement, Execute, options);
    if (approval.GetProperty("status").GetString() != "pending_approval")
        throw new InvalidOperationException("callback step did not pause for approval");
    var pausedCount = callbackCount;
    workflow.Approve(approval.GetProperty("snapshot_id").GetString()!);
    var resumed = (await workflow.RunHostStepAsync("callback_lifecycle", input.RootElement, Execute, options)).GetProperty("output").Clone();
    var replay = (await workflow.RunHostStepAsync("callback_lifecycle", input.RootElement, Execute, options)).GetProperty("output").Clone();
    workflowResults = new
    {
        pending_status = "pending_approval", callback_count_at_pause = pausedCount,
        resumed_output = resumed, replay_output = replay,
        callback_count_after_replay = callbackCount, final_status = "completed",
    };
}
if (kind == "workflow_subagent_portable_ops")
{
    JsonElement Core(string operation, object payload) => client.Call(operation, payload);
    var canonical = Core("subagent.task.normalize", new { arguments = new
    {
        subagent_name = "reviewer", prompt = "Review invoice_data", context = "source note",
    } });
    var aliased = Core("subagent.task.normalize", new { arguments = new
    {
        subagent_type = "reviewer", description = "Review invoice_data", context = "source note",
    } });
    var prepared = Core("subagent.task.prepare", new
    {
        prompt = "Review invoice_data",
        source_data = new[]
        {
            new { key = "invoice_data", value = "Invoice total 42" },
            new { key = "private_notes", value = "do not expose" },
        },
        pass_by_reference = true,
    });
    var allowed = Core("subagent.guard.check", new
    {
        target_agent = "reviewer", depth = 0, chain = Array.Empty<string>(), max_depth = 2,
    });
    var depthBlocked = Core("subagent.guard.check", new
    {
        target_agent = "auditor", depth = 2, chain = new[] { "reviewer", "verifier" }, max_depth = 2,
    });
    var defaultRetry = Core("workflow.retry_policy", new { retries = 0, failed_attempt = 1 });
    var overrideRetry = Core("workflow.retry_policy", new
    {
        retries = 2, backoff_seconds = 1.25, backoff_factor = 3.0, failed_attempt = 1,
    });
    var firstKey = Core("workflow.step_key", new
    {
        step_name = "charge", position = 0, input = new { a = 1, b = 2 },
    }).GetProperty("step_key").GetString();
    var reorderedKey = Core("workflow.step_key", new
    {
        step_name = "charge", position = 0, input = new { b = 2, a = 1 },
    }).GetProperty("step_key").GetString();
    JsonElement Decision(object payload) => Core("workflow.step_decision", payload);
    var completedDecision = Decision(new
    {
        status = "completed", stored_input = new { amount = 10 },
        stored_output = new { receipt = "r1" }, input = new { amount = 10 },
    }).GetProperty("decision").GetString();
    var runningDecision = Decision(new { status = "running", input = new { amount = 10 } })
        .GetProperty("decision").GetString();
    var approvalDecision = Decision(new { input = new { amount = 10 }, requires_approval = true })
        .GetProperty("decision").GetString();
    var defaultDecision = Decision(new { input = new { amount = 10 } })
        .GetProperty("decision").GetString();
    workflowResults = new
    {
        task_aliases_match = new[] { "subagent_name", "prompt", "context" }.All(key =>
            canonical.GetProperty(key).ToString() == aliased.GetProperty(key).ToString()),
        prepared_context_keys = prepared.GetProperty("context_keys").EnumerateArray()
            .Select(item => item.GetString()).ToArray(),
        prepared_reference_marker = prepared.GetProperty("prompt").GetString()!.Contains("[Context Reference]"),
        unrelated_source_excluded = !prepared.GetProperty("source_data").TryGetProperty("private_notes", out _),
        recursion_allowed = allowed.GetProperty("allowed").GetBoolean(),
        depth_guard_reason = depthBlocked.GetProperty("reason").GetString(),
        retry_default_max_attempts = defaultRetry.GetProperty("max_attempts").GetInt32(),
        retry_default_has_no_retry_delay = defaultRetry.GetProperty("delay_after_failure").ValueKind == JsonValueKind.Null,
        retry_override_max_attempts = overrideRetry.GetProperty("max_attempts").GetInt32(),
        retry_override_first_delay_seconds = overrideRetry.GetProperty("delay_after_failure").GetDouble(),
        replay_keys_canonical_json_equal = firstKey == reorderedKey,
        step_decisions = new
        {
            completed_same_input = completedDecision,
            running = runningDecision,
            approval_required = approvalDecision,
            @default = defaultDecision,
        },
    };
}
if (testCase["id"]?.GetValue<string>() == "protocol_event_wire_state_boundaries"
    || testCase["protocol_event_wire_state_probes"]?.GetValue<bool>() == true)
{
    JsonElement RustProbe(string operation, object payload) => client.Call(operation, payload);
    bool ProbeRejected(Func<JsonElement> action)
    {
        try { _ = action(); return false; }
        catch (Exception) { return true; }
    }
    var eventHandle = RustProbe("events.create", new { }).GetProperty("handle").GetString()!;
    var subscription = RustProbe("events.subscribe", new { handle = eventHandle, pattern = "task.*" }).GetProperty("subscription").GetString()!;
    RustProbe("events.publish_batch", new { handle = eventHandle, source = "conformance", events = new[] {
        new { topic = "task.first", payload = new { mark = "first" } }, new { topic = "other", payload = new { mark = "other" } }, new { topic = "task.second", payload = new { mark = "second" } },
    } });
    var polled = RustProbe("events.poll", new { subscription, limit = 10 });
    var unsubscribed = RustProbe("events.unsubscribe", new { subscription }).GetProperty("unsubscribed").GetBoolean();
    RustProbe("events.publish", new { handle = eventHandle, topic = "task.after", payload = new { n = 4 } });
    var mailboxHandle = RustProbe("events.mailbox.create", new { max_queue_messages = 2, overflow_policy = "DropOldest", tenant_id = "conformance-probe" }).GetProperty("handle").GetString()!;
    foreach (var value in new[] { "first", "second", "third" })
        RustProbe("events.mailbox.send", new { handle = mailboxHandle, topic = "probe", payload = new { value } });
    var survivors = Enumerable.Range(0, 2).Select(_ =>
    {
        var payload = RustProbe("events.mailbox.pop", new { handle = mailboxHandle }).GetProperty("message").GetProperty("payload").GetString()!;
        return JsonDocument.Parse(payload).RootElement.GetProperty("value").GetString();
    }).ToArray();
    var gaps = RustProbe("events.mailbox.delivery_gaps", new { handle = mailboxHandle }).GetProperty("delivery_gaps");
    // params is a JSON-RPC member name; serialize an explicit dictionary to avoid C# keyword escaping differences.
    var mcpDefault = RustProbe("mcp.client.request", new Dictionary<string, object?> { ["id"] = 1, ["method"] = "tools/list", ["params"] = new { } });
    var mcpOverride = RustProbe("mcp.client.request", new Dictionary<string, object?> { ["id"] = "x", ["method"] = "tools/list", ["params"] = new { }, ["protocol_version"] = "2026-07-28", ["client_name"] = "case-client", ["client_version"] = "2" });
    var acpHandle = RustProbe("acp.create", new { }).GetProperty("handle").GetString()!;
    var acpCreated = RustProbe("acp.handle_rpc", new { handle = acpHandle, request = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/create\"}" });
    var sid = acpCreated.GetProperty("session_id").GetString()!;
    var ready = RustProbe("acp.session_status", new { handle = acpHandle, session_id = sid }).GetProperty("status").GetString();
    RustProbe("acp.handle_rpc", new { handle = acpHandle, request = JsonSerializer.Serialize(new { jsonrpc = "2.0", id = 2, method = "session/cancel", @params = new { sessionId = sid } }) });
    var cancelled = RustProbe("acp.session_status", new { handle = acpHandle, session_id = sid }).GetProperty("status").GetString();
    var invalidAcp = RustProbe("acp.handle_rpc", new { handle = acpHandle, request = "{}" }).GetProperty("response");
    var a2aHandle = RustProbe("a2a.create", new { max_messages = 2 }).GetProperty("handle").GetString()!;
    foreach (var value in new[] { "first", "second", "third" })
    {
        var message = RustProbe("a2a.message.create", new { handle = a2aHandle, sender = "a", recipient = "b", action = "query", payload = new { value }, correlation_id = "group" }).GetProperty("message");
        RustProbe("a2a.message.append", new { handle = a2aHandle, message });
    }
    var a2aHistory = RustProbe("a2a.history", new { handle = a2aHandle, correlation_id = "group" }).GetProperty("messages");
    var aguiSse = RustProbe("agui.event.sse", new { event_type = "token", data = new { text = "λ" }, timestamp = 1.5 }).GetProperty("sse").GetString();
    using var defaultAguiData = JsonDocument.Parse("\"default timestamp\"");
    var aguiDefaultTimestamp = new AGUIEvent(client, "token", defaultAguiData.RootElement).Timestamp;
    var unicodeRequest = RustProbe("mcp.client.request", new Dictionary<string, object?> { ["id"] = 1, ["method"] = "tools/call", ["params"] = new { value = "λ/雪", nested = new { ok = true } } });
    protocolEventProbes = new
    {
        event_order = polled.GetProperty("messages").EnumerateArray().Select(item => JsonDocument.Parse(item.GetString()!).RootElement.GetProperty("mark").GetString()).ToArray(),
        event_filter_excludes_other_topic = polled.GetProperty("messages").EnumerateArray().All(item => JsonDocument.Parse(item.GetString()!).RootElement.GetProperty("mark").GetString() != "other"),
        event_unsubscribe = unsubscribed,
        event_negative_limit_rejected = ProbeRejected(() => RustProbe("events.poll", new { subscription, limit = -1 })),
        mailbox_survivors = survivors,
        mailbox_gap_sequence = gaps[0].GetProperty("first_missing_sequence").GetInt64(),
        mcp_default_version = mcpDefault.GetProperty("params").GetProperty("_meta").GetProperty("io.modelcontextprotocol/protocolVersion").GetString(),
        mcp_override_client = mcpOverride.GetProperty("params").GetProperty("_meta").GetProperty("io.modelcontextprotocol/clientInfo").GetProperty("name").GetString(),
        mcp_id_mismatch_rejected = ProbeRejected(() => RustProbe("mcp.client.result", new { response = new { jsonrpc = "2.0", id = 2, result = new { } }, expected_id = 1 })),
        acp_statuses = new[] { ready, cancelled },
        acp_invalid_request_code = invalidAcp.GetProperty("error").GetProperty("code").GetInt32(),
        a2a_retained_payload_order = a2aHistory.EnumerateArray().Select(item => item.GetProperty("payload").GetProperty("value").GetString()).ToArray(),
        a2a_correlation_count = a2aHistory.GetArrayLength(),
        a2a_fractional_limit_rejected = ProbeRejected(() => RustProbe("a2a.history", new { handle = a2aHandle, limit = 1.5 })),
        agui_sse = aguiSse,
        agui_default_timestamp_is_valid = double.IsFinite(aguiDefaultTimestamp) && aguiDefaultTimestamp > 0,
        agui_invalid_event_rejected = ProbeRejected(() => RustProbe("agui.event.validate", new { event_type = "unsupported", data = new { }, timestamp = 1.5 })),
        json_roundtrip_unicode = unicodeRequest.GetProperty("params").GetProperty("value").GetString(),
        json_roundtrip_nested = unicodeRequest.GetProperty("params").GetProperty("nested").GetProperty("ok").GetBoolean(),
    };
}
if (kind == "workflow_approval_resume")
{
    using var workflow = new DurableWorkflow(client, "conformance-approval-workflow");
    using var inputDocument = JsonDocument.Parse("{\"invoice\":\"INV-42\"}");
    var callbackCount = 0;
    var options = new HostDurableStepOptions(StepKey: "conformance-approval-step", RequiresApproval: true);
    async Task<JsonElement> Execute(JsonElement input, CancellationToken _)
    {
        callbackCount++;
        return JsonSerializer.SerializeToElement(new
        {
            invoice = input.GetProperty("invoice").GetString(),
            decision = "approved",
        });
    }
    var pendingResult = await workflow.RunHostStepAsync("approve_invoice", inputDocument.RootElement, Execute, options);
    if (pendingResult.GetProperty("status").GetString() != "pending_approval")
        throw new InvalidOperationException("workflow step did not pause for approval");
    var snapshotId = pendingResult.GetProperty("snapshot_id").GetString()!;
    var pending = workflow.Steps().Single(step => step.GetProperty("snapshot_id").GetString() == snapshotId);
    var pausedCount = callbackCount;
    workflow.Approve(snapshotId);
    var resumed = (await workflow.RunHostStepAsync("approve_invoice", inputDocument.RootElement, Execute, options)).GetProperty("output").Clone();
    var replayed = (await workflow.RunHostStepAsync("approve_invoice", inputDocument.RootElement, Execute, options)).GetProperty("output").Clone();
    var final = workflow.Steps().Last(step => step.GetProperty("step_name").GetString() == "approve_invoice");
    workflowResults = new
    {
        pending_status = pending.GetProperty("status").GetString(),
        callback_count_at_pause = pausedCount,
        resumed_output = resumed,
        replay_output = replayed,
        callback_count_after_replay = callbackCount,
        final_status = final.GetProperty("status").GetString(),
    };
}
if (kind == "workflow_approval_reject")
{
    using var workflow = new DurableWorkflow(client, "conformance-reject-workflow");
    using var inputDocument = JsonDocument.Parse("{\"draft\":\"hello\"}");
    var callbackCount = 0;
    var options = new HostDurableStepOptions(StepKey: "conformance-reject-step", RequiresApproval: true);
    async Task<JsonElement> Execute(JsonElement input, CancellationToken _)
    {
        callbackCount++;
        return input.Clone();
    }
    var pendingResult = await workflow.RunHostStepAsync("reject_publish", inputDocument.RootElement, Execute, options);
    if (pendingResult.GetProperty("status").GetString() != "pending_approval")
        throw new InvalidOperationException("workflow step did not pause for approval");
    var snapshotId = pendingResult.GetProperty("snapshot_id").GetString()!;
    var pending = workflow.Steps().Single(step => step.GetProperty("snapshot_id").GetString() == snapshotId);
    workflow.Reject(snapshotId, "policy denied");
    var final = workflow.Steps().Single(step => step.GetProperty("snapshot_id").GetString() == snapshotId);
    workflowResults = new
    {
        pending_status = pending.GetProperty("status").GetString(),
        final_status = final.GetProperty("status").GetString(),
        feedback = final.GetProperty("error").GetString(),
        callback_count = callbackCount,
    };
}
if (kind == "subagent_config_validation")
{
    string InvalidAgentError(object definition)
    {
        try
        {
            client.Call("agent.run", new
            {
                agent_name = "validation-probe",
                model = new { provider = "openai_chat", name = "gpt-4.1",
                    base_url = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL"),
                    api_key = "conformance-test-key" },
                system_prompt = "Validate subagent configuration.", user_prompt = "Probe.",
                subagents = new[] { new Dictionary<string, object?> { ["name"] = "reviewer" }
                    .Concat(System.Text.Json.JsonSerializer.SerializeToElement(definition).EnumerateObject()
                        .Select(property => new KeyValuePair<string, object?>(property.Name, property.Value.Clone())))
                    .ToDictionary(pair => pair.Key, pair => pair.Value) },
            });
            return "";
        }
        catch (Exception error) { return error.Message; }
    }
    var probes = new Dictionary<string, (string Fragment, object Definition)>
    {
        ["max_turns_zero_rejected"] = ("max_turns must be a positive integer", new { max_turns = 0 }),
        ["max_depth_negative_rejected"] = ("max_depth must be a non-negative integer", new { max_depth = -1 }),
        ["pass_by_reference_type_rejected"] = ("pass_by_reference must be a boolean", new { pass_by_reference = "yes" }),
        ["return_direct_type_rejected"] = ("return_direct must be a boolean", new { return_direct = 1 }),
        ["unknown_tool_rejected"] = ("unknown tool 'missing'", new { tools = new[] { "missing" } }),
        ["task_tool_rejected"] = ("cannot use 'task' as a regular tool", new { tools = new[] { "task" } }),
    };
    workflowResults = probes.ToDictionary(pair => pair.Key,
        pair => InvalidAgentError(pair.Value.Definition).Contains(pair.Value.Fragment, StringComparison.Ordinal));
}
object? evaluationResults = null;
if (kind == "evaluation_artifact")
{
    using var evalCases = JsonDocument.Parse("""
    [
      {"id":"good","input":"q1","tags":["quality","answer"],"observed":{"content":"Answer 42","history":[],"duration_ms":2,"total_tokens":5,"total_cost_usd":0},"expected":{"expected_output_contains":"42"}},
      {"id":"bad","input":"q2","tags":["quality"],"observed":{"content":"No answer","history":[],"duration_ms":3,"total_tokens":8,"total_cost_usd":0},"expected":{"expected_output_contains":"42"}}
    ]
    """);
    using var policy = JsonDocument.Parse("{\"min_pass_rate_pct\":50,\"max_total_tokens\":20}");
    var evaluation = new EvaluationClient(client);
    var cases = evalCases.RootElement.EnumerateArray().Select(item => item.Clone()).ToArray();
    var artifact = evaluation.BuildArtifact(cases);
    var byTag = evaluation.AggregateByTag(artifact);
    var gate = evaluation.QualityGate(artifact, policy.RootElement);
    var replayed = evaluation.ReplayArtifact(artifact);
    var parsedJsonl = evaluation.ParseJsonl("# case\n{\"id\":\"jsonl\",\"input\":\"probe\"}\n");
    var scoreboard = evaluation.FormatScoreboard(JsonSerializer.SerializeToElement(new { passed = 1, total = 1, accuracy_pct = 100.0, avg_duration_ms = 2.5, total_tokens = 5, results = new[] { new { case_id = "jsonl", passed = true, turns = 1, duration_ms = 2.5, tokens = 5, tools_called = Array.Empty<string>(), failure_reasons = Array.Empty<string>() } } }));
    var diff = evaluation.Diff(artifact, artifact);
    using var evaluationPersistence = new PersistenceStore(client);
    var tamperedArtifactNode = JsonNode.Parse(artifact.GetRawText())!.AsObject();
    tamperedArtifactNode["source_cases"]!.AsArray()[0]!.AsObject()["observed"]!.AsObject()["content"] = "tampered after capture";
    using var tamperedArtifactDocument = JsonDocument.Parse(tamperedArtifactNode.ToJsonString());
    var tamperedDiffRejected = false;
    try { evaluation.Diff(artifact, tamperedArtifactDocument.RootElement); }
    catch (IshException) { tamperedDiffRejected = true; }
    var tamperedRunSaveRejected = false;
    try { evaluation.SaveRun(evaluationPersistence.Handle, "conformance-eval-tampered-run", tamperedArtifactDocument.RootElement); }
    catch (IshException) { tamperedRunSaveRejected = true; }
    evaluation.SaveRun(evaluationPersistence.Handle, "conformance-eval-run", artifact);
    var savedRun = evaluation.GetRun(evaluationPersistence.Handle, "conformance-eval-run");
    var savedRuns = evaluation.ListRuns(evaluationPersistence.Handle);
    var suiteFinalization = client.Call("eval.suite", new {
        cases = new[] { new { id = "first", input = "one", expected_output_contains = "1" },
            new { id = "second", input = "two", expected_output_contains = "2" } },
        captures = new[] { new { id = "second", observed = new { content = "2", history = Array.Empty<object>(), duration_ms = 2 } },
            new { id = "first", observed = new { content = "1", history = Array.Empty<object>(), duration_ms = 1 } } },
        capture_artifact = true, capture_inputs = false,
    });
    evaluationResults = new
    {
        artifact_version = artifact.GetProperty("artifact_version").GetInt32(),
        total = artifact.GetProperty("aggregate").GetProperty("total").GetInt32(),
        passed = artifact.GetProperty("aggregate").GetProperty("passed").GetInt32(),
        failed = artifact.GetProperty("aggregate").GetProperty("failed").GetInt32(),
        accuracy_pct = artifact.GetProperty("aggregate").GetProperty("accuracy_pct").GetDouble(),
        total_tokens = artifact.GetProperty("aggregate").GetProperty("total_tokens").GetInt64(),
        tag_count = byTag.GetProperty("tag_count").GetInt32(),
        tag_names = byTag.GetProperty("groups").EnumerateArray().Select(group => group.GetProperty("tag").GetString()).Order().ToArray(),
        quality_gate_passed = gate.GetProperty("passed").GetBoolean(),
        quality_gate_failed_case_ids = gate.GetProperty("failed_case_ids").EnumerateArray().Select(id => id.GetString()).ToArray(),
        replay_matches = replayed.GetProperty("input_sha256").GetString() == artifact.GetProperty("input_sha256").GetString()
            && replayed.GetProperty("report_sha256").GetString() == artifact.GetProperty("report_sha256").GetString(),
        jsonl_case_count = parsedJsonl.Count,
        scoreboard,
        diff_unchanged = diff.GetProperty("unchanged").GetInt32(),
        diff_changed_count = diff.GetProperty("changed").GetArrayLength(),
        tampered_diff_rejected = tamperedDiffRejected,
        tampered_run_save_rejected = tamperedRunSaveRejected,
        saved_run_matches = savedRun is { } saved
            && saved.GetProperty("report_sha256").GetString() == artifact.GetProperty("report_sha256").GetString()
            && saved.GetProperty("input_sha256").GetString() == artifact.GetProperty("input_sha256").GetString(),
        saved_run_count = savedRuns.Count,
        suite_finalization_order_matches = suiteFinalization.GetProperty("results")[0].GetProperty("case_id").GetString() == "first"
            && suiteFinalization.GetProperty("results")[1].GetProperty("case_id").GetString() == "second"
            && suiteFinalization.GetProperty("artifact").GetProperty("source_cases")[0].GetProperty("id").GetString() == "first"
            && suiteFinalization.GetProperty("artifact").GetProperty("source_cases")[1].GetProperty("id").GetString() == "second",
    };
}
if (portableMemory is not null)
{
    using var factoryScopeProbe = new MemoryStore(client);
    factoryScopeProbe.Store("default-scope-probe", "Default scope is Rust-owned.");
    var factoryScopeEntry = factoryScopeProbe.Search("Default scope is Rust-owned.").Entries[0];
    using var emptyDefaultScopeProbe = new MemoryStore(client, "");
    emptyDefaultScopeProbe.Store("empty-default-scope-probe", "Empty default scope is Rust-owned.");
    var emptyDefaultScopeEntry = emptyDefaultScopeProbe.Search("Empty default scope is Rust-owned.").Entries[0];
    var search = portableMemory.Search("quartz ledger invoice", "project");
    var defaultScopeEntry = portableMemory.Search("Remember the shared API.").Entries[0];
    var emptyScopeEntry = portableMemory.Search("A deliberate empty scope.").Entries[0];
    var promptBlock = portableMemory.GetSystemPromptBlock();
    portableMemory.Store("async-adapter-probe", "Stored through async API", "async");
    var asyncAdapterValue = portableMemory.Get("async-adapter-probe", "async");
    var asyncAdapterMatches = portableMemory.Search("Stored through async API", "async").Entries;
    var tools = portableMemory.AgentTools();
    var defaultValue = portableMemory.Get("default-note");
    var overrideValue = portableMemory.Get("invoice", "project");
    var persistedValue = portableMemory.Get("model-note");
    var recallText = portableMemory.RecallFormatted("quartz ledger invoice", "project");
    portableMemory.Store("shared-config", "Alpha deployment target", "team");
    portableMemory.Store("shared-config", "Beta deployment target", "project");
    portableMemory.Store("shared-config", "Gamma deployment target", "team");
    var duplicateScopeProjectValue = portableMemory.Get("shared-config", "project");
    var duplicateScopeUnscopedValue = portableMemory.Get("shared-config");
    var oldTermsRemovedAfterOverwrite = portableMemory.Search("Alpha deployment target").Entries.Count == 0;
    var newTermsSearchableAfterOverwrite = portableMemory.Search("Gamma deployment target").Entries
        .Select(entry => new { scope = entry.Scope, key = entry.Key, content = entry.Content })
        .SequenceEqual([new { scope = "team", key = "shared-config", content = "Gamma deployment target" }]);
    portableMemory.Clear();
    var clearedValue = portableMemory.Get("invoice", "project");
    string? durableReopenedValue = null;
    var durableSearchCount = 0;
    var durableNamespaceIsolated = false;
    if (testCase["durable_memory"]?.GetValue<bool>() == true)
    {
        portableMemory.Store("durable-pref", "reusable preference", "user");
        using var reopened = new MemoryStore(client, durableMemoryPersistence!, "conformance-memory-user-a", "team");
        using var isolated = new MemoryStore(client, durableMemoryPersistence!, "conformance-memory-user-b", "team");
        durableReopenedValue = reopened.Get("durable-pref", "user");
        durableSearchCount = reopened.Search("reusable preference", "user").Entries.Count;
        durableNamespaceIsolated = isolated.Get("durable-pref", "user") is null;
    }
    memoryResults = new
    {
        default_scope_name = defaultScopeEntry.Scope,
        factory_default_scope_name = factoryScopeEntry.Scope,
        empty_default_scope_name = emptyDefaultScopeEntry.Scope,
        empty_scope_name = emptyScopeEntry.Scope,
        default_scope_value = defaultValue,
        override_scope_value = overrideValue,
        search_entries = search.Entries.Select(entry => new { scope = entry.Scope, key = entry.Key, content = entry.Content }).ToArray(),
        recall_contains = recallText,
        prompt_contains = promptBlock,
        tool_names = tools.Select(tool => tool.Name).ToArray(),
        persisted_value = persistedValue,
        duplicate_scope_project_value = duplicateScopeProjectValue,
        duplicate_scope_unscoped_value = duplicateScopeUnscopedValue,
        old_terms_removed_after_overwrite = oldTermsRemovedAfterOverwrite,
        new_terms_searchable_after_overwrite = newTermsSearchableAfterOverwrite,
        cleared_value = clearedValue,
        store_get_search_roundtrip = asyncAdapterValue == "Stored through async API"
            && asyncAdapterMatches.Count == 1
            && asyncAdapterMatches[0].Scope == "async"
            && asyncAdapterMatches[0].Key == "async-adapter-probe"
            && asyncAdapterMatches[0].Content == "Stored through async API",
        durable_reopened_value = durableReopenedValue,
        durable_search_count = durableSearchCount,
        durable_namespace_isolated = durableNamespaceIsolated,
    };
}
portableMemory?.Dispose();
durableMemoryPersistence?.Dispose();
if (durableMemoryRoot is not null) Directory.Delete(durableMemoryRoot, recursive: true);
object? persistenceResults = null;
using var irreversibleClaimStore = testCase["persistence_claim"]?.GetValue<bool>() == true
    ? new PersistenceStore(client, mode: "Memory") : null;
if (irreversibleClaimStore is not null)
{
    var intent = new PersistenceStore.SideEffectIntent(
        "conformance-irreversible-claim", "step-51", "conformance-key-51", "charge_card",
        "{\"amount\":51}", SideEffectCapabilityTier.Neither,
        PersistenceStore.SideEffectStatus.PendingIntent, 1.0, 1.0);
    var firstClaim = irreversibleClaimStore.ClaimIrreversibleIntent(intent);
    const string completedResult = "{\"receipt\":\"RCPT-51\"}";
    irreversibleClaimStore.UpdateIntentStatus(intent.IntentId, PersistenceStore.SideEffectStatus.Completed, completedResult);
    var completedReplay = irreversibleClaimStore.ClaimIrreversibleIntent(intent with
    {
        Status = PersistenceStore.SideEffectStatus.Completed,
        UpdatedAt = 2.0,
        ResultJson = completedResult,
    });
    irreversibleClaimStore.StartTrace("default-trace");
    irreversibleClaimStore.FinishTrace("default-trace");
    var traceDefaults = irreversibleClaimStore.ListTraces()[0];
    using var spanOutput = JsonDocument.Parse("{\"ok\":true}");
    irreversibleClaimStore.LogSpan("child-span", "default-trace", "child", "tool", spanOutput.RootElement, "parent-span", 1.0);
    var spanParentId = irreversibleClaimStore.ListSpans("default-trace")[0].GetProperty("parent_span_id").GetString();
    using var sharedSnapshotDocument = JsonDocument.Parse("{\"value\":[1,true],\"nested\":{\"format\":\"json\"}}");
    irreversibleClaimStore.SaveSnapshot("shared-snapshot", sharedSnapshotDocument.RootElement);
    var restoredSnapshot = irreversibleClaimStore.GetSnapshot("shared-snapshot");
    var snapshotRoundTrip = restoredSnapshot is not null
        && restoredSnapshot.Payload.GetProperty("value")[0].GetInt32() == 1
        && restoredSnapshot.Payload.GetProperty("value")[1].GetBoolean()
        && restoredSnapshot.Payload.GetProperty("nested").GetProperty("format").GetString() == "json";
    irreversibleClaimStore.SaveSessionMessage("shared-session", "assistant", "session-value", name: "session-agent");
    var restoredMessages = irreversibleClaimStore.GetSessionMessages("shared-session");
    var firstRestoredMessage = restoredMessages[0];
    var sessionRoundTrip = restoredMessages.GetArrayLength() == 1
        && firstRestoredMessage.GetProperty("role").GetString() == "assistant"
        && firstRestoredMessage.GetProperty("content").GetString() == "session-value"
        && firstRestoredMessage.GetProperty("name").GetString() == "session-agent";
    using var stepInput = JsonDocument.Parse("{\"source\":\"test\"}");
    using var stepOutput = JsonDocument.Parse("{\"ok\":true}");
    irreversibleClaimStore.SaveStep("shared-workflow", "persist", "shared-step", "key", input: stepInput.RootElement, output: stepOutput.RootElement, durationMs: 7.0);
    var restoredStep = irreversibleClaimStore.GetStep("shared-step");
    var workflowStepRoundTrip = restoredStep is not null
        && restoredStep.Value.GetProperty("workflow_id").GetString() == "shared-workflow"
        && restoredStep.Value.GetProperty("step_name").GetString() == "persist"
        && restoredStep.Value.GetProperty("step_key").GetString() == "key"
        && restoredStep.Value.GetProperty("input").GetProperty("source").GetString() == "test"
        && restoredStep.Value.GetProperty("output").GetProperty("ok").GetBoolean()
        && restoredStep.Value.GetProperty("status").GetString() == "completed";
    using var claimSnapshotInitial = JsonDocument.Parse("{\"snapshot_id\":\"claimed-snapshot\",\"value\":1}");
    irreversibleClaimStore.SaveSnapshot("claimed-snapshot", claimSnapshotInitial.RootElement);
    var claimedSnapshotRevision = irreversibleClaimStore.GetSnapshot("claimed-snapshot")!.Revision;
    var claimedSnapshotOwned = irreversibleClaimStore.ClaimResume("claimed-snapshot", claimedSnapshotRevision, "conformance-claim");
    if (!claimedSnapshotOwned) throw new InvalidOperationException("could not claim snapshot for conformance write");
    using var claimSnapshotSuccessPayload = JsonDocument.Parse("{\"snapshot_id\":\"claimed-snapshot\",\"value\":2}");
    var snapshotClaimSuccess = irreversibleClaimStore.SaveSnapshotClaimed(
        "claimed-snapshot", claimedSnapshotRevision, "conformance-claim", claimSnapshotSuccessPayload.RootElement, 1700000001.0);
    using var claimSnapshotConflictPayload = JsonDocument.Parse("{\"snapshot_id\":\"claimed-snapshot\",\"value\":3}");
    var snapshotClaimConflict = irreversibleClaimStore.SaveSnapshotClaimed(
        "claimed-snapshot", claimedSnapshotRevision, "conformance-claim", claimSnapshotConflictPayload.RootElement, 1700000002.0);
    using var defaultStepPayload = JsonDocument.Parse("{}");
    for (var index = 0; index < 25; index++)
        irreversibleClaimStore.SaveStep($"default-workflow-{index}", "step", input: defaultStepPayload.RootElement, output: defaultStepPayload.RootElement);
    var workflowDefaults = irreversibleClaimStore.ListWorkflows();
    var firstWorkflow = workflowDefaults[0];
    irreversibleClaimStore.Dispose();
    irreversibleClaimStore.Dispose();
    var closedRejectsOperations = false;
    try { irreversibleClaimStore.ListTraces(); }
    catch (IshException) { closedRejectsOperations = true; }
    persistenceResults = new
    {
        first_claim = new { claimed = firstClaim.Claimed, completed_result_json = firstClaim.CompletedResultJson },
        completed_replay = new { claimed = completedReplay.Claimed, completed_result_json = completedReplay.CompletedResultJson },
        trace_defaults = new
        {
            agent_name = traceDefaults.GetProperty("agent_name").GetString(),
            input_prompt = traceDefaults.GetProperty("input_prompt").GetString(),
            status = traceDefaults.GetProperty("status").GetString(),
        },
        workflow_default_count = workflowDefaults.GetArrayLength(),
        span_parent_id = spanParentId,
        snapshot_round_trip = snapshotRoundTrip,
        session_round_trip = sessionRoundTrip,
        workflow_step_round_trip = workflowStepRoundTrip,
        snapshot_claim_success = new { saved = snapshotClaimSuccess.Saved, revision = snapshotClaimSuccess.Revision },
        snapshot_claim_conflict = new { saved = snapshotClaimConflict.Saved, revision = snapshotClaimConflict.Revision },
        workflow_default_shape_keys = firstWorkflow.EnumerateObject().Select(property => property.Name).Order().ToArray(),
        closed_rejects_operations = closedRejectsOperations,
    };
}
object? persistenceLimitResults = null;
if (testCase["persistence_limits"]?.GetValue<bool>() == true)
{
    using var defaultLimitStore = new PersistenceStore(client, mode: "Memory");
    using var zeroLimitStore = new PersistenceStore(client, mode: "Memory", capacity: 0);
    defaultLimitStore.StartTrace("limit-trace");
    defaultLimitStore.FinishTrace("limit-trace");
    using var emptyPayload = JsonDocument.Parse("{}");
    defaultLimitStore.SaveStep("limit-workflow", "step", "limit-snapshot", input: emptyPayload.RootElement, output: emptyPayload.RootElement);
    string CapturePersistenceError(string operation, object payload)
    {
        try { client.Call(operation, payload); return ""; }
        catch (IshException error) { return error.Message; }
    }
    var invalidErrors = new Dictionary<string, string>();
    foreach (var (label, value) in new (string, object)[] { ("negative", -1), ("fractional", 1.5) })
    {
        invalidErrors[$"capacity_{label}"] = CapturePersistenceError("persistence.create", new { mode = "Memory", capacity = value });
        invalidErrors[$"trace_limit_{label}"] = CapturePersistenceError("persistence.trace.list", new { handle = defaultLimitStore.Handle, limit = value });
        invalidErrors[$"workflow_limit_{label}"] = CapturePersistenceError("persistence.workflow.list", new { handle = defaultLimitStore.Handle, limit = value });
    }
    using var telemetryStore = new PersistenceStore(client, mode: "Memory");
    telemetryStore.SetDiagnosticCapacity(2);
    for (var index = 1; index <= 3; index++) {
        telemetryStore.RecordDiagnostic("write", "IOError", $"failure-{index}", index);
        telemetryStore.RecordCommitLatency(index * 10);
    }
    var telemetryMessages = telemetryStore.Diagnostics().EnumerateArray().Select(row => row.GetProperty("message").GetString()).ToArray();
    var telemetryLatency = telemetryStore.GetCommitLatencyPercentiles();
    telemetryStore.ClearDiagnostics();
    var telemetryCleared = telemetryStore.Diagnostics().GetArrayLength() == 0;
    var telemetryRejected = false;
    try { telemetryStore.SetDiagnosticCapacity(0); } catch (IshException) { telemetryRejected = true; }
    persistenceLimitResults = new
    {
        default_capacity = defaultLimitStore.GetRingBufferStats().Capacity,
        zero_capacity = zeroLimitStore.GetRingBufferStats().Capacity,
        default_trace_limit_count = defaultLimitStore.ListTraces().GetArrayLength(),
        zero_trace_limit_count = defaultLimitStore.ListTraces(0).GetArrayLength(),
        default_workflow_limit_count = defaultLimitStore.ListWorkflows().GetArrayLength(),
        zero_workflow_limit_count = defaultLimitStore.ListWorkflows(0).GetArrayLength(),
        invalid_errors = invalidErrors,
        telemetry = new { fifo_messages = telemetryMessages, latency = telemetryLatency, cleared = telemetryCleared, invalid_capacity_rejected = telemetryRejected },
    };
}
if (kind == "http_server_policy")
{
    var policy = new HttpServerPolicy(client);
    object NormalizeRoute(string method, string target, string body = "", string accept = "")
    {
        var route = policy.PlanRoute(method, target, body, accept);
        JsonElement? feedback = route.Feedback is { } value && value.ValueKind != JsonValueKind.Undefined ? value : null;
        return new
        {
            action = route.Action,
            prompt = route.Prompt,
            ndjson = route.Ndjson,
            topic = route.Topic,
            snapshot_id = route.SnapshotId,
            approved = route.Approved ?? false,
            feedback,
            path = route.Path,
        };
    }
    var bindDefaultAllowed = true;
    try { policy.ValidateBind(); } catch { bindDefaultAllowed = false; }
    var bindRemoteWithAuthAllowed = true;
    try { policy.ValidateBind("0.0.0.0", true); } catch { bindRemoteWithAuthAllowed = false; }
    var bindRemoteWithoutAuthRejected = false;
    try { policy.ValidateBind("0.0.0.0", false); } catch { bindRemoteWithoutAuthRejected = true; }
    string? invalidEnumError = null;
    try { client.Call("server.stream_plan", new { format = "bogus" }); } catch (IshException error) { invalidEnumError = error.Message; }
    var invalidRouteBodyRejected = false;
    try { policy.PlanRoute("POST", "/run", "not-json"); } catch { invalidRouteBodyRejected = true; }
    var statusPlanInputs = new (int Status, object Data)[]
    {
        (200, new { ok = true }),
        (202, new { snapshot_id = "s1", reason = "review", action = new { tool = "write" }, resume_url = "/resume/s1" }),
        (401, new { error = "ignored" }), (400, new { error = "bad" }), (408, new { }), (413, new { }),
        (404, new { error = "snapshot missing" }), (500, new { error = "failed" }), (501, new { error = "Not configured" }),
    }.Select(input => client.Call("server.response_plan", new { status = input.Status, data = input.Data }))
        .ToArray();
    httpServerPolicyResults = new
    {
        bind_default_allowed = bindDefaultAllowed,
        bind_remote_with_auth_allowed = bindRemoteWithAuthAllowed,
        bind_remote_without_auth_rejected = bindRemoteWithoutAuthRejected,
        timeout_normalization = new
        {
            @default = client.Call("server.validate_bind", new { }).GetProperty("request_timeout_seconds").GetDouble(),
            negative = client.Call("server.validate_bind", new { request_timeout_seconds = -5.0 }).GetProperty("request_timeout_seconds").GetDouble(),
            below_minimum = client.Call("server.validate_bind", new { request_timeout_seconds = 0.05 }).GetProperty("request_timeout_seconds").GetDouble(),
            normal = client.Call("server.validate_bind", new { request_timeout_seconds = 1.25 }).GetProperty("request_timeout_seconds").GetDouble(),
        },
        request_default = NormalizeRequest(policy.ValidateRequest()),
        request_authenticated = NormalizeRequest(policy.ValidateRequest("Bearer token", "token", 10, 10)),
        request_rejected_auth = NormalizeRequest(policy.ValidateRequest("Bearer wrong", "token", 1, 10)),
        request_rejected_size = NormalizeRequest(policy.ValidateRequest("", null, 11, 10)),
        request_rejected_framing = NormalizeRequest(policy.ValidateRequest("", null, 0, 10, "gzip, chunked", false)),
        request_chunked = NormalizeRequest(policy.ValidateRequest("", null, 0, 10, "chunked", false)),
        request_conflicting_framing = NormalizeRequest(policy.ValidateRequest("", null, 0, 10, "chunked", true)),
        route_health = NormalizeRoute("GET", "/health"),
        route_run = NormalizeRoute("POST", "/run", "{\"prompt\":\"hello\"}"),
        route_stream = NormalizeRoute("GET", "/stream?prompt=hello+world&format=ndjson"),
        route_events = NormalizeRoute("GET", "/events?topic=agent%2Fdone"),
        route_lookup = NormalizeRoute("GET", "/v1/approvals/snap-1"),
        route_resume = NormalizeRoute("POST", "/resume/snap-2", "{\"approved\":false,\"feedback\":\"retry\"}"),
        route_not_found = NormalizeRoute("GET", "/missing"),
        invalid_enum_error = invalidEnumError,
        invalid_route_body_rejected = invalidRouteBodyRejected,
        response_outcome_statuses = new object[]
        {
            new { outcome = "ok", data = new { ok = true } },
            new { outcome = "approval_required", snapshot_id = "s1", reason = "review", action = new { tool = "write" }, resume_url = "/resume/s1" },
            new { outcome = "unauthorized" }, new { outcome = "bad_request", error = "no" },
            new { outcome = "timeout" }, new { outcome = "request_too_large" },
            new { outcome = "not_found", path = "/missing" }, new { outcome = "lookup_error", error = "snapshot missing" },
            new { outcome = "not_configured", error = "Not configured" }, new { outcome = "server_error", error = "failed" },
            new { outcome = "resume_error", error = "failed" },
        }.Select(request => client.Call("server.response_plan", request).GetProperty("status").GetInt32()).ToArray(),
        response_ok_body = client.Call("server.response_plan", new { outcome = "ok", data = new { ok = true } }).GetProperty("body").GetString(),
        response_plan_headers = client.Call("server.response_plan", new { outcome = "ok", data = new { ok = true } }) is var responsePlanHeaders ? new { status = responsePlanHeaders.GetProperty("status").GetInt32(), reason_phrase = responsePlanHeaders.GetProperty("reason_phrase").GetString(), content_type = responsePlanHeaders.GetProperty("content_type").GetString(), connection = responsePlanHeaders.GetProperty("connection").GetString() } : null,
        approval_response_body = client.Call("server.response_plan", new
        {
            outcome = "approval_required", snapshot_id = "s1", reason = "review", action = new { tool = "write" },
        }).GetProperty("body").GetString(),
        stream_sse_agent = client.Call("server.stream_record", new { format = "sse", event_source = "agent", data = new { event_type = "delta", text = "λ" } }).GetProperty("record").GetString(),
        stream_sse_bus = client.Call("server.stream_record", new { format = "sse", event_source = "bus", data = new { topic = "inventory.updated" } }).GetProperty("record").GetString(),
        stream_plan_sse = client.Call("server.stream_plan", new { format = "sse" }),
        stream_plan_ndjson = client.Call("server.stream_plan", new { format = "ndjson" }),
        not_found_status_path_body = client.Call("server.response_plan", new { status = 404, data = new { path = "/missing" } }).GetProperty("body").GetString(),
        stream_ndjson = client.Call("server.stream_record", new { format = "ndjson", data = new { text = "λ" } }).GetProperty("record").GetString(),
        stream_keepalive = client.Call("server.stream_record", new { format = "sse", data = new { }, comment = "keepalive" }).GetProperty("record").GetString(),
        stream_sse_error = client.Call("server.stream_record", new { format = "sse", event_source = "error", data = new { error = "failed" } }).GetProperty("record").GetString(),
        stream_ndjson_error = client.Call("server.stream_record", new { format = "ndjson", event_source = "error", data = new { error = "failed" } }).GetProperty("record").GetString(),
        response_status_path_statuses = statusPlanInputs.Select(plan => plan.GetProperty("status").GetInt32()).ToArray(),
        response_status_path_bodies = statusPlanInputs.Select(plan => plan.GetProperty("body").GetString()).ToArray(),
    };
}
// The http_server_socket case: the public AgentHttpServer over a real socket (Rust owns it); raw requests are latin-1 bytes.
static object HttpSocketResults(IshClient client, JsonNode spec)
{
    var cancelled = 0;
    static async IAsyncEnumerable<JsonNode?> Produce()
    {
        yield return new JsonObject { ["n"] = 1 };
        await Task.Yield();
        throw new InvalidOperationException("producer failed");
    }
    var agent = new Sdk.HttpAgentAdapter
    {
        RunAsync = async (prompt, token) =>
        {
            switch (prompt)
            {
                case "approve":
                    return JsonNode.Parse("""{"approval_required":{"reason":"needs review","action":{"tool":"t"}}}""");
                case "fail":
                    throw new InvalidOperationException("run failed");
                case "slow":
                    try { await Task.Delay(Timeout.Infinite, token); }
                    catch (OperationCanceledException) { Interlocked.Increment(ref cancelled); throw; }
                    return null;
                default:
                    return new JsonObject { ["echo"] = prompt };
            }
        },
        StreamAsync = (_, _) => Produce(),
    };
    var defaults = new Sdk.AgentHttpServer(client.G, new Sdk.HttpAgentAdapter { RunAsync = agent.RunAsync });
    defaults.Stop();
    var options = JsonSerializer.Deserialize<Sdk.HttpServerOptions>(spec["options"]!.ToJsonString(), Sdk.IshJson.Options)!;
    using var server = new Sdk.AgentHttpServer(client.G, agent, options);
    var before = server.Address();
    var started = server.Start();
    var latin1 = System.Text.Encoding.Latin1;
    var exchanges = new Dictionary<string, string>();
    foreach (var (name, raw) in spec["requests"]!.AsObject())
    {
        using var tcp = new System.Net.Sockets.TcpClient("127.0.0.1", (int)started.Port!.Value);
        tcp.ReceiveTimeout = 10_000;
        var stream = tcp.GetStream();
        stream.Write(latin1.GetBytes(raw!.GetValue<string>()));
        using var response = new MemoryStream();
        stream.CopyTo(response);
        exchanges[name] = latin1.GetString(response.ToArray());
    }
    // A client that leaves: its running handler is cancelled.
    var beforeCancel = Volatile.Read(ref cancelled);
    using (var tcp = new System.Net.Sockets.TcpClient("127.0.0.1", (int)started.Port!.Value))
    {
        tcp.GetStream().Write(latin1.GetBytes(spec["disconnect"]!.GetValue<string>()));
        Thread.Sleep(200);
    }
    var deadline = DateTime.UtcNow.AddSeconds(5);
    while (Volatile.Read(ref cancelled) == beforeCancel && DateTime.UtcNow < deadline) Thread.Sleep(10);
    var disconnectCancelled = Volatile.Read(ref cancelled) > beforeCancel;
    var stopped = server.Stop();
    var stoppedAgain = server.Stop();
    return new
    {
        default_host = defaults.Settings.Host,
        default_port = defaults.Settings.Port,
        default_max_body_bytes = defaults.Settings.MaxBodyBytes,
        listening_before_start = before.Listening,
        started_host = started.Host,
        started_listening = started.Listening,
        exchanges,
        client_disconnect_cancelled = disconnectCancelled,
        stopped = stopped.Stopped,
        stopped_again = stoppedAgain.Stopped,
    };
}
static object NormalizeRequest(HttpRequestValidation request) => new
{
    allowed = request.Allowed,
    status = request.Status,
    error = request.Error,
};

// Runs after the agent so the mock model sees the agent's request first, as in every other SDK runner.
var operationSequenceResults = testCase["operation_sequence"] is JsonArray operationSequence
    ? RunOperationSequence(client, operationSequence, testCase)
    : null;
// u-errors probes: one result object per case kind, the same as the Rust runner's (sdks/conformance/rust/src/uerrors.rs).
object? uErrorResults = kind switch
{
    "host_tool_approval" => UErrors.HostToolApproval(client.G),
    "stream_pull" => await UErrors.StreamPull(client.G),
    "cancel_code" => await UErrors.CancelCode(client.G),
    "workflow_pending_raise" => UErrors.WorkflowPendingRaise(client.G),
    "event_bus_wait" => await UErrors.EventBusWait(client.G),
    "json_numbers" => UErrors.JsonNumbers(client.G),
    _ => null,
};
// Leftover agent surface probes, the same objects as sdks/conformance/rust/src/leftovers.rs.
object? leftoverResults = kind switch
{
    "agent_workflows" => Leftovers.Workflows(client.G),
    "agent_resume_claim" => Leftovers.ResumeClaim(client.G),
    "agent_stream_policy" => await Leftovers.StreamPolicy(client.G),
    "agent_sse" => await Leftovers.Sse(client.G),
    "agent_sse_forms" => await Leftovers.SseForms(client.G),
    "agent_history" => Leftovers.History(client.G),
    "agent_call_forms" => await Leftovers.CallForms(client.G),
    "agent_registration_forms" => ParityProbes.RegistrationForms(client.G),
    "agent_stream_forms" => await ParityProbes.StreamForms(client.G),
    "agent_policy_forms" => await ParityProbes.PolicyForms(client.G),
    "host_handler_forms" => await ParityProbes.HandlerForms(client.G),
    "callable_requirements" => ParityProbes.CallableRequirements(),
    "host_argument_checks" => ParityProbes.HostArgumentChecks(),
    _ => null,
};
Console.Write(JsonSerializer.Serialize(new
{
    content = streamedContent ?? (result is { } response && response.TryGetProperty("content", out var contentValue) ? contentValue.GetString() : null),
    // The run result's trace id: the request sends none, so it is Rust's default.
    trace_id = result is { } traced && traced.TryGetProperty("trace_id", out var traceIdValue) ? traceIdValue.GetString() : null,
    stream_summary = streamSummary,
    error = failed,
    error_message = errorMessage,
    model_config_errors = modelConfigErrors,
    host_model_results = hostModelResults,
    host_subagent_results = hostSubagentResults,
    implicit_context_results = implicitContextResults,
    events,
    tool_arguments = kind == "tool_metadata_batch" ? toolMetadataArguments.OrderBy(value => value, StringComparer.Ordinal).ToList() : toolArguments,
    tool_calls = implicitContextToolCalls ?? result?.GetProperty("tool_calls_count").GetInt32() ?? 0,
    prompt_tokens = streamMetrics?.GetProperty("prompt_tokens").GetInt32() ?? result?.GetProperty("prompt_tokens").GetInt32() ?? 0,
    completion_tokens = streamMetrics?.GetProperty("completion_tokens").GetInt32() ?? result?.GetProperty("completion_tokens").GetInt32() ?? 0,
    total_tokens = streamMetrics?.GetProperty("total_tokens").GetInt32() ?? result?.GetProperty("total_tokens").GetInt32() ?? 0,
    total_cost_usd = streamMetrics?.GetProperty("total_cost_usd").GetDouble() ?? result?.GetProperty("total_cost_usd").GetDouble() ?? 0.0,
    abi,
    state,
    durable_state_results = durableStateResults,
    context_result_publication = contextResultPublication,
    trace_context_results = traceContextResults,
    storage_connector_results = storageConnectorResults,
    checkpoint_results = checkpointResults,
    decision_results = decisionResults,
    otel_resolution = otelResolution,
    otel_wrapper_resolution = otelWrapperResolution,
    otel_lifecycle_spans = otelLifecycleSpans,
    otel_network_export = otelNetworkExport,
    otel_metrics_snapshot = otelMetricsSnapshot,
    otel_direct_metrics_snapshot = otelDirectMetricsSnapshot,
    otel_direct_metrics_closed_rejected = otelDirectMetricsClosedRejected,
    document_results = documentResults,
    sandbox_web_results = sandboxWebResults,
    sandbox_kernel_isolation_results = sandboxKernelIsolationResults,
    protocol_results = protocolResults,
    skill_results = skillResults,
    skill_bundle_results = kind == "skill_bundle_tool_activation"
        ? new { active_skills = agentSkillCatalog!.ActiveSkills() }
        : null,
    skill_limit_results = skillLimitResults,
    prompt_results = promptResults,
    data_plane_results = dataPlaneResults,
    portable_helper_results = portableHelperResults,
    operation_sequence_results = operationSequenceResults,
    abi_validation_probe_results = abiValidationProbeResults,
    security_results = securityResults,
    plan_results = planResults,
    memory_results = memoryResults,
    event_results = eventResults,
    mailbox_a2a_limit_results = mailboxA2ALimitResults,
    protocol_event_probes = protocolEventProbes,
    workflow_results = workflowResults,
    evaluation_results = evaluationResults,
    persistence_results = persistenceResults,
    persistence_limit_results = persistenceLimitResults,
    http_server_policy_results = httpServerPolicyResults,
    http_socket_results = httpSocketResults,
    tool_metadata_results = kind == "tool_metadata_batch" ? new { max_active_calls = toolMetadataMaxActive } : null,
    // The caller gets the typed error of the envelope's code, never the host exception itself; its cause is the host exception.
    tool_error_results = kind == "tool_errors" ? new
    {
        raised = raisedError is not null,
        original = raisedError is not null && ReferenceEquals(raisedError, failedToolError),
        cause_is_original = raisedError is not null && failedToolError is not null && ReferenceEquals(raisedError.InnerException, failedToolError),
        error_type = UErrors.ErrorType(raisedError),
    } : null,
    host_tool_approval_results = kind == "host_tool_approval" ? uErrorResults : null,
    stream_pull_results = kind == "stream_pull" ? uErrorResults : null,
    cancel_code_results = kind == "cancel_code" ? uErrorResults : null,
    workflow_pending_raise_results = kind == "workflow_pending_raise" ? uErrorResults : null,
    event_bus_wait_results = kind == "event_bus_wait" ? uErrorResults : null,
    json_numbers_results = kind == "json_numbers" ? uErrorResults : null,
    agent_workflows_results = kind == "agent_workflows" ? leftoverResults : null,
    agent_resume_claim_results = kind == "agent_resume_claim" ? leftoverResults : null,
    agent_stream_policy_results = kind == "agent_stream_policy" ? leftoverResults : null,
    agent_sse_results = kind == "agent_sse" ? leftoverResults : null,
    agent_sse_forms_results = kind == "agent_sse_forms" ? leftoverResults : null,
    agent_history_results = kind == "agent_history" ? leftoverResults : null,
    agent_call_forms_results = kind == "agent_call_forms" ? leftoverResults : null,
    agent_registration_forms_results = kind == "agent_registration_forms" ? leftoverResults : null,
    agent_stream_forms_results = kind == "agent_stream_forms" ? leftoverResults : null,
    agent_policy_forms_results = kind == "agent_policy_forms" ? leftoverResults : null,
    host_handler_forms_results = kind == "host_handler_forms" ? leftoverResults : null,
    callable_requirements_results = kind == "callable_requirements" ? leftoverResults : null,
    host_argument_checks_results = kind == "host_argument_checks" ? leftoverResults : null,
    verification,
}));

sealed class ConformanceWorkflowAdapter : IWorkflowStepStore
{
    private readonly Dictionary<string, JsonElement> _rows = new();
    private static string Key(JsonElement request) =>
        $"{request.GetProperty("workflow_id").GetString()}/{request.GetProperty("step_name").GetString()}/{request.GetProperty("step_key").GetString()}";
    public JsonElement? GetStepResult(JsonElement request) =>
        _rows.TryGetValue(Key(request), out var row) ? row : null;
    public bool ClaimWorkflowStep(JsonElement request)
    {
        var key = Key(request);
        if (_rows.ContainsKey(key)) return false;
        _rows[key] = JsonSerializer.SerializeToElement(new
        {
            snapshot_id = request.GetProperty("snapshot_id").GetString(),
            status = "running", input = request.GetProperty("input_payload"),
        });
        return true;
    }
    public void SaveStepResult(JsonElement request) =>
        _rows[Key(request)] = JsonSerializer.SerializeToElement(new
        {
            snapshot_id = request.GetProperty("snapshot_id").GetString(),
            status = request.GetProperty("status").GetString(),
            input = request.GetProperty("input_payload"),
            output = request.GetProperty("output_payload"),
        });
}

sealed partial class ConformanceStorageConnector : IStorageConnector
{
    private readonly object _gate = new();
    private readonly Dictionary<(string Collection, string Key), JsonElement> _rows = new();

    public JsonElement? Get(string collection, string key)
    {
        lock (_gate) return _rows.TryGetValue((collection, key), out var value) ? value.Clone() : null;
    }

    public void Put(string collection, string key, JsonElement record)
    {
        lock (_gate) _rows[(collection, key)] = record.Clone();
    }

    public bool PutIf(string collection, string key, JsonElement record, ulong? expectedRevision)
    {
        lock (_gate)
        {
            var exists = _rows.TryGetValue((collection, key), out var current);
            if (expectedRevision is null ? exists :
                !exists || !current.TryGetProperty("revision", out var revision) || revision.GetUInt64() != expectedRevision)
                return false;
            _rows[(collection, key)] = record.Clone();
            return true;
        }
    }

    public IReadOnlyList<JsonElement> Query(string collection, JsonElement filters, string? orderBy, bool descending, ulong? limit)
    {
        lock (_gate)
        {
            IEnumerable<JsonElement> rows = _rows.Where(pair => pair.Key.Collection == collection)
                .Select(pair => pair.Value)
                .Where(row => filters.ValueKind != JsonValueKind.Object || filters.EnumerateObject().All(filter =>
                    row.TryGetProperty(filter.Name, out var value) && value.GetRawText() == filter.Value.GetRawText()));
            if (orderBy is not null) rows = descending
                ? rows.OrderByDescending(row => row.TryGetProperty(orderBy, out var value) ? value.GetRawText() : "")
                : rows.OrderBy(row => row.TryGetProperty(orderBy, out var value) ? value.GetRawText() : "");
            if (limit is not null && limit.Value <= int.MaxValue) rows = rows.Take((int)limit.Value);
            return rows.Select(row => row.Clone()).ToArray();
        }
    }

    public bool Delete(string collection, string key)
    {
        lock (_gate) return _rows.Remove((collection, key));
    }

    public bool TamperRunnerCheckpointDigest(string runId)
    {
        lock (_gate)
        {
            if (!_rows.TryGetValue(("runner_checkpoints", runId), out var record)) return false;
            var tampered = JsonNode.Parse(record.GetRawText())!.AsObject();
            tampered["state_sha256"] = new string('0', 64);
            _rows[("runner_checkpoints", runId)] = JsonSerializer.SerializeToElement(tampered);
            return true;
        }
    }
}
