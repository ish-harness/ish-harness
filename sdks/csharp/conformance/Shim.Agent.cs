// Shim.Agent.cs is TEST-HARNESS GLUE, not SDK code (see Shim.cs).
// The agent adapter (typed AgentRunRequest, tool table, host subagent dispatch, delegation, Run/RunAsync/StreamAsync,
// Agent, ModelCascade) is generated into the SDK (ish/Agent.g.cs). The runner only needs its names (global aliases in
// Shim.cs) and the runner's client, whose run methods forward to the generated client.

using System.Text.Json;
using Ish.Harness;

namespace Ish.Conformance.Glue;

public sealed partial class IshClient
{
    public JsonElement Run(AgentRunRequest request) => G.Run(request);

    public Task<JsonElement> RunAsync(AgentRunRequest request, CancellationToken cancellationToken = default) => G.RunAsync(request, cancellationToken);

    public IAsyncEnumerable<JsonElement> StreamAsync(AgentRunRequest request, CancellationToken cancellationToken = default) =>
        G.StreamAsync(request, cancellationToken);

    public Task<JsonElement> RunWithPolicyAsync(AgentRunRequest request, DataPlanePolicy policy, CancellationToken cancellationToken = default) =>
        G.RunWithPolicyAsync(request, policy.Facade, cancellationToken);
}
