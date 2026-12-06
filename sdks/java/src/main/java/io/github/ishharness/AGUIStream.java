package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.JsonNodeFactory;

/** Shared Rust AG-UI stream with FIFO delivery. */
public final class AGUIStream implements AutoCloseable {
  private final IshClient client;
  private final String handle;

  public AGUIStream(IshClient client) {
    this.client = client;
    handle = client.invoke("agui.stream.create", JsonNodeFactory.instance.objectNode())
        .path("handle").asText();
  }

  public double emit(String eventType, JsonNode data) {
    return emit(eventType, data, null);
  }

  public double emit(String eventType, JsonNode data, Double timestamp) {
    var request = JsonNodeFactory.instance.objectNode()
        .put("handle", handle)
        .put("event_type", eventType)
        .put("timestamp", timestamp);
    request.set("data", data);
    return client.invoke("agui.stream.emit", request).path("timestamp").asDouble();
  }

  public JsonNode receive() {
    return receive(0);
  }

  /** Read the next event, optionally waiting for an emit or finish. */
  public JsonNode receive(long timeoutMillis) {
    return client.invoke("agui.stream.receive", JsonNodeFactory.instance.objectNode()
        .put("handle", handle)
        .put("timeout_ms", timeoutMillis));
  }

  /** Finish the stream. Queued events remain available to receive. */
  public void finish() {
    client.invoke("agui.stream.close", JsonNodeFactory.instance.objectNode().put("handle", handle));
  }

  /** Release the stream handle and discard any unread events. */
  @Override
  public void close() {
    client.invoke("handle.close", JsonNodeFactory.instance.objectNode().put("handle", handle));
  }
}
