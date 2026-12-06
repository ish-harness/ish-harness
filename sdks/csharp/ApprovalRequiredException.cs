using System.Text.Json;

namespace Ish.Harness;

/// <summary>Signals that an agent action is waiting for human approval.</summary>
public sealed class ApprovalRequiredException : Exception
{
    public ApprovalRequiredException(string snapshotId, string reason, JsonElement action)
        : base(reason)
    {
        SnapshotId = snapshotId ?? throw new ArgumentNullException(nameof(snapshotId));
        Reason = reason ?? throw new ArgumentNullException(nameof(reason));
        if (action.ValueKind != JsonValueKind.Object)
            throw new ArgumentException("Approval action must be a JSON object.", nameof(action));
        Action = action.Clone();
    }

    public string SnapshotId { get; }
    public string Reason { get; }
    public JsonElement Action { get; }
}
