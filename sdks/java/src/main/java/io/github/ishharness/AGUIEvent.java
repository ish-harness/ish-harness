package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Objects;

/** AG-UI event validated and encoded by the shared Rust runtime. */
public final class AGUIEvent {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String eventType;
  private final JsonNode data;
  private final double timestamp;

  /**
   * Creates and Rust-validates an AG-UI event with an optional Unix-seconds timestamp.
   *
   * @param client shared runtime client
   * @param eventType event type
   * @param data event payload
   * @param timestamp optional Unix-seconds timestamp
   */
  public AGUIEvent(IshClient client, String eventType, JsonNode data, Double timestamp) {
    this.client = Objects.requireNonNull(client, "client");
    this.eventType = Objects.requireNonNull(eventType, "eventType");
    this.data = data == null ? JSON.getNodeFactory().nullNode() : data.deepCopy();
    var request = JSON.createObjectNode().put("event_type", this.eventType);
    request.set("data", this.data);
    if (timestamp != null) request.put("timestamp", timestamp);
    JsonNode validated = client.invoke("agui.event.validate", request);
    this.timestamp = validated.path("timestamp").asDouble();
  }

  /**
   * Creates and validates an event using the current time as its timestamp.
   *
   * @param client shared runtime client
   * @param eventType event type
   * @param data event payload
   */
  public AGUIEvent(IshClient client, String eventType, JsonNode data) {
    this(client, eventType, data, null);
  }

  /**
   * Returns the event type.
   *
   * @return the event type
   */
  public String eventType() {
    return eventType;
  }

  /**
   * Returns a defensive copy of the event payload.
   *
   * @return a defensive copy of the payload
   */
  public JsonNode data() {
    return data.deepCopy();
  }

  /**
   * Returns the event timestamp in Unix seconds.
   *
   * @return the event timestamp in Unix seconds
   */
  public double timestamp() {
    return timestamp;
  }

  /**
   * Encodes this event using the shared runtime's server-sent-event format.
   *
   * @return the event encoded as an SSE record
   */
  public String toSse() {
    return client.invoke("agui.event.sse", payload()).path("sse").asText();
  }

  private JsonNode payload() {
    Map<String, Object> value = new LinkedHashMap<>();
    value.put("event_type", eventType);
    value.put("data", data);
    value.put("timestamp", timestamp);
    return JSON.valueToTree(value);
  }
}
