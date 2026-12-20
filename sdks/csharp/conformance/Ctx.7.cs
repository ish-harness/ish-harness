// Ctx fields of run_case's final result assembly (main.rs lines 7804-7996), declared by Phase7.
using System.Text.Json.Nodes;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal sealed partial class Ctx
{
    public JsonNode? FinalContent;
    public JsonNode? ToolArgsOut;
    public JsonNode? ToolCallsOut;
    public JsonNode? ToolMetadataResults;
    public JsonNode? ToolErrorResults;
    public JsonNode? UErrorResults;
    public JsonNode? LeftoverResults;
    public Func<string, JsonNode?> LeftoverResult = null!;
    public Func<string, JsonNode?> NewKindResult = null!;
    public JsonNode? MetricSrc;
    public JsonNode? PromptTokens;
    public JsonNode? CompletionTokens;
    public JsonNode? TotalTokens;
    public JsonNode? TotalCostUsd;
    public JsonNode? TraceId;
    public JsonNode? Verification;
    public JsonNode? OperationSequenceResults;
    public JsonNode? Abi;
    public List<JsonNode?> EventsOut = new();
}
