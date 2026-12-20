// run_case locals of main.rs lines 3931-5058 (slice S6, Runner.Phase3).
using System.Text.Json.Nodes;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal sealed partial class Ctx
{
    public JsonNode? StateVal;
    public JsonNode? DurableStateResults;
    public JsonNode? DocumentResults;
    public JsonNode? SandboxKernelIsolationResults;
    public JsonNode? SandboxWebResults;
    public JsonNode? ProtocolResults;
    public JsonNode? ProtocolEventProbes;
}
