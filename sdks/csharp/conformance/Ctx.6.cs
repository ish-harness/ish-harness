// Ctx fields of run_case lines 7162-7803 (slice S9): the top-level locals of that range.
using System.Text.Json.Nodes;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal sealed partial class Ctx
{
    public JsonNode? EvaluationResults;
    public JsonNode? PersistenceResults;
    public JsonNode? PersistenceLimitResults;
    public JsonNode? HttpServerPolicyResults;
    public JsonNode? SkillBundleResults;
    public JsonNode? HostModelResults;
}
