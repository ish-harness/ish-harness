package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.DeserializationFeature;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import io.github.ishharness.AsyncHostModelHandler;
import io.github.ishharness.HostModelProvider;
import io.github.ishharness.HostModelRequest;
import io.github.ishharness.IshClient;
import io.github.ishharness.ModelResponse;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionStage;

/** Test helper: a host model whose handler takes Rust's model request as JSON and answers with its response as JSON (a
 * JsonNode, a Map or a ModelResponse, or a CompletionStage of one). */
final class JsonModels {
  private static final ObjectMapper JSON = new ObjectMapper().configure(DeserializationFeature.FAIL_ON_UNKNOWN_PROPERTIES, false);

  @FunctionalInterface
  interface Handler {
    Object generate(JsonNode request) throws Exception;
  }

  @FunctionalInterface
  interface CancellableHandler {
    Object generate(JsonNode request, IshClient.CancellationToken cancellation) throws Exception;
  }

  private JsonModels() {}

  static HostModelProvider json(Handler generate) {
    return json((request, cancellation) -> generate.generate(request));
  }

  static HostModelProvider json(CancellableHandler generate) {
    return new HostModelProvider((AsyncHostModelHandler) (request, cancellation) -> {
      Object value = generate.generate(JSON.valueToTree(request), cancellation);
      CompletionStage<?> stage = value instanceof CompletionStage<?> pending ? pending : CompletableFuture.completedFuture(value);
      return stage.thenApply(JsonModels::response);
    });
  }

  private static ModelResponse response(Object value) {
    return value instanceof ModelResponse response ? response : JSON.convertValue(value, ModelResponse.class);
  }
}
