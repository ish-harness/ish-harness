// Ctx fields of run_case lines 6127-7161 (slice S8): the top-level locals of that range.
using System.Text.Json.Nodes;

namespace Ish.Harness.Conformance;

public sealed partial class Ctx
{
    public JsonNode? PlanResults;
    public JsonNode? MemoryResults;
    public JsonNode? EventResults;
    public JsonNode? MailboxA2aLimitResults;
    public JsonNode? WorkflowResults;
}
