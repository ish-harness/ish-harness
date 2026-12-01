package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.Objects;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.CompletionStage;
import java.util.function.Function;

/** Runs host callbacks around the shared Rust side-effect state machine. */
public final class TransactionalSideEffectSupport {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String persistenceHandle;

  public enum CapabilityTier {
    StableIdempotency,
    StatusLookup,
    Neither
  }

  @FunctionalInterface
  public interface Executor {
    CompletionStage<JsonNode> execute(String toolName, JsonNode arguments, String idempotencyKey);
  }

  public record Request(
      String intentId,
      String stepId,
      String idempotencyKey,
      String toolName,
      JsonNode arguments,
      CapabilityTier capabilityTier) {
    public Request {
      Objects.requireNonNull(intentId, "intentId");
      Objects.requireNonNull(stepId, "stepId");
      Objects.requireNonNull(idempotencyKey, "idempotencyKey");
      Objects.requireNonNull(toolName, "toolName");
      Objects.requireNonNull(capabilityTier, "capabilityTier");
    }
  }

  public TransactionalSideEffectSupport(IshClient client, String persistenceHandle) {
    this.client = Objects.requireNonNull(client, "client");
    if (persistenceHandle == null || persistenceHandle.isBlank())
      throw new IllegalArgumentException("persistenceHandle is required");
    this.persistenceHandle = persistenceHandle;
  }

  public CompletionStage<JsonNode> execute(
      Request request,
      Executor execute,
      Function<String, ? extends CompletionStage<Optional<JsonNode>>> statusLookup) {
    Objects.requireNonNull(request, "request");
    Objects.requireNonNull(execute, "execute");
    ObjectNode payload =
        JSON.createObjectNode()
            .put("handle", persistenceHandle)
            .put("intent_id", request.intentId())
            .put("step_id", request.stepId())
            .put("idempotency_key", request.idempotencyKey())
            .put("tool_name", request.toolName())
            .put("capability_tier", request.capabilityTier().name());
    payload.set("arguments", request.arguments() == null ? JSON.getNodeFactory().nullNode() : request.arguments());
    try {
      JsonNode result =
          client.runTransactionalSideEffect(
              JSON.writeValueAsString(payload), request.toolName(), request.idempotencyKey(),
              execute, statusLookup);
      return CompletableFuture.completedFuture(result);
    } catch (Throwable error) {
      return CompletableFuture.failedFuture(unwrap(error));
    }
  }

  private static Throwable unwrap(Throwable error) {
    return error instanceof CompletionException && error.getCause() != null
        ? error.getCause()
        : error;
  }
}
