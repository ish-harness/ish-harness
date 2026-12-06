package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.Objects;

/** Lifecycle adapter backed by the shared Rust metrics accumulator. */
public final class MetricsInterceptor implements AutoCloseable {
  private final Metrics metrics;

  public MetricsInterceptor(IshClient client) {
    this.metrics = new Metrics(Objects.requireNonNull(client, "client"));
  }

  public String handle() {
    return metrics.handle();
  }

  public void onLifecycle(JsonNode request) {
    metrics.onLifecycle(request);
  }

  public JsonNode snapshot() {
    return metrics.snapshot();
  }

  @Override
  public void close() {
    metrics.close();
  }
}
