namespace Ish.Harness;

/// <summary>Convenience adapter exposing the shared Rust progressive Blackboard tool.</summary>
public sealed class ProgressiveContext
{
    private readonly ContextStore _context;
    private readonly string? _defaultKey;

    public ProgressiveContext(ContextStore context, string? defaultKey = null)
    {
        _context = context ?? throw new ArgumentNullException(nameof(context));
        _defaultKey = defaultKey;
    }

    /// <summary>Return only the Rust-defined Blackboard tool, matching Python ProgressiveContext.GetTools.</summary>
    public IReadOnlyList<AgentTool> GetTools(string agentName = "agent") =>
        _context.AgentToolsInternal(agentName, _defaultKey, blackboardOnly: true);
}
