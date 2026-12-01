using System.Text.Json;

namespace Ish.Harness;

/// <summary>Storage callbacks for durable host steps. Rust owns all workflow transitions.</summary>
public interface IWorkflowPersistenceAdapter
{
    JsonElement? GetStepResult(JsonElement request);
    bool ClaimWorkflowStep(JsonElement request);
    void SaveStepResult(JsonElement request);
}
