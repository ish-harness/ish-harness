// Run_case locals of main.rs lines 5059-6126 (slice S7, Runner.Phase4).
using System.Text.Json.Nodes;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal sealed partial class Ctx
{
    public JsonNode? SkillResults;
    public JsonNode? SkillLimitResults;
    public JsonNode? PromptResults;
    public JsonNode? SecurityResults;
    public JsonNode? DataPlaneResults;
    public JsonNode? PortableHelperResults;
    public JsonNode? AbiValidationProbeResults;
}
