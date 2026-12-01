using System.Text.Json;
using System.Text.Json.Nodes;

namespace Ish.Harness;

public enum SideEffectCapabilityTier
{
    StableIdempotency,
    StatusLookup,
    Neither,
}

public sealed record TransactionalSideEffectRequest(
    string IntentId,
    string StepId,
    string IdempotencyKey,
    string ToolName,
    JsonNode? Arguments,
    SideEffectCapabilityTier CapabilityTier);

/// <summary>Runs host callbacks around the shared Rust side-effect state machine.</summary>
public sealed class TransactionalSideEffectSupport
{
    private readonly IshClient _client;
    private readonly string _persistenceHandle;

    public TransactionalSideEffectSupport(IshClient client, string persistenceHandle)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        ArgumentException.ThrowIfNullOrWhiteSpace(persistenceHandle);
        _persistenceHandle = persistenceHandle;
    }

    public async Task<JsonNode?> ExecuteAsync(TransactionalSideEffectRequest request,
        Func<string, JsonNode?, string, CancellationToken, Task<JsonNode?>> execute,
        Func<string, CancellationToken, Task<JsonNode?>>? statusLookup = null,
        CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(request);
        ArgumentNullException.ThrowIfNull(execute);
        cancellationToken.ThrowIfCancellationRequested();
        var payload = new
        {
            handle = _persistenceHandle,
            intent_id = request.IntentId,
            step_id = request.StepId,
            idempotency_key = request.IdempotencyKey,
            tool_name = request.ToolName,
            arguments = request.Arguments?.DeepClone(),
            capability_tier = request.CapabilityTier.ToString()
        };
        Exception? callbackFailure = null;
        try
        {
            var response = await _client.RunTransactionalSideEffectAsync(
                JsonSerializer.Serialize(payload, IshClient.JsonDefaults.Options), (toolName, arguments) =>
                {
                    try
                    {
                        cancellationToken.ThrowIfCancellationRequested();
                        JsonNode? result;
                        if (toolName == "__ish_status_lookup")
                        {
                            if (statusLookup is null)
                                throw new IshException("Status lookup required but not provided");
                            var idempotencyKey = arguments.GetProperty("idempotency_key").GetString()
                                ?? throw new IshException("Status lookup request omitted idempotency_key");
                            result = statusLookup(idempotencyKey, cancellationToken)
                                .ConfigureAwait(false).GetAwaiter().GetResult();
                        }
                        else if (toolName == request.ToolName)
                        {
                            var input = JsonNode.Parse(arguments.GetRawText());
                            result = execute(toolName, input, request.IdempotencyKey, cancellationToken)
                                .ConfigureAwait(false).GetAwaiter().GetResult();
                        }
                        else
                        {
                            throw new IshException($"Rust requested unexpected side-effect callback '{toolName}'");
                        }
                        return JsonSerializer.Serialize(result, IshClient.JsonDefaults.Options);
                    }
                    catch (Exception error)
                    {
                        callbackFailure = error;
                        throw;
                    }
                }).ConfigureAwait(false);
            return JsonNode.Parse(response.GetRawText());
        }
        catch when (callbackFailure is not null)
        {
            System.Runtime.ExceptionServices.ExceptionDispatchInfo.Capture(callbackFailure).Throw();
            throw;
        }
    }
}
