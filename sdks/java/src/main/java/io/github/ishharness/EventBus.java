package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.ArrayList;

/** Pollable event bus backed by the shared Rust event runtime. */
public final class EventBus implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String handle;
  private boolean closed;

  public record EventDeliveryFailure(String eventId, String topic, String handler, String errorType, double timestamp) {}

  public EventBus(IshClient client, String topicGrammar) {
    this(client, topicGrammar, null);
  }

  public EventBus(IshClient client, String topicGrammar, Integer diagnosticCapacity) {
    this.client = Objects.requireNonNull(client, "client");
    Map<String, Object> options = new java.util.HashMap<>();
    if (topicGrammar != null) options.put("grammar", topicGrammar);
    if (diagnosticCapacity != null) options.put("diagnostic_capacity", diagnosticCapacity);
    this.handle = invoke("events.create", options).path("handle").asText();
  }

  public EventBus(IshClient client) {
    this(client, (String) null, null);
  }

  public EventBus(IshClient client, int diagnosticCapacity) {
    this(client, null, diagnosticCapacity);
  }

  public String handle() {
    return handle;
  }

  public JsonNode publish(String topic, JsonNode payload, String source) {
    Map<String, Object> options = new java.util.HashMap<>();
    options.put("handle", handle);
    options.put("topic", topic);
    options.put("payload", payload);
    if (source != null) options.put("source", source);
    return invoke("events.publish", options).path("event").deepCopy();
  }

  public JsonNode publish(String topic, JsonNode payload) {
    return publish(topic, payload, null);
  }

  public List<JsonNode> publishBatch(List<JsonNode> events, String source) {
    Map<String, Object> options = new java.util.HashMap<>();
    options.put("handle", handle);
    options.put("events", events);
    if (source != null) options.put("source", source);
    JsonNode result = invoke("events.publish_batch", options);
    return toList(result.path("events"));
  }

  public List<JsonNode> publishBatch(List<JsonNode> events) {
    return publishBatch(events, null);
  }

  public String subscribe(String pattern) {
    Map<String, Object> options = new java.util.HashMap<>();
    options.put("handle", handle);
    if (pattern != null) options.put("pattern", pattern);
    return invoke("events.subscribe", options).path("subscription").asText();
  }

  public String subscribe() {
    return subscribe(null);
  }

  public List<EventDeliveryFailure> deliveryFailures() {
    List<EventDeliveryFailure> rows = new ArrayList<>();
    invoke("events.failures", Map.of("handle", handle)).path("failures").forEach(row -> rows.add(new EventDeliveryFailure(
        row.path("event_id").asText(), row.path("topic").asText(), row.path("handler").asText(),
        row.path("error_type").asText(), row.path("timestamp").asDouble())));
    return List.copyOf(rows);
  }

  public void clearDeliveryFailures() {
    invoke("events.clear_failures", Map.of("handle", handle));
  }

  /** Returns Rust-owned EventBus agent tool descriptors. */
  public List<JsonNode> getTools(String agentName) {
    Map<String, Object> args = new java.util.HashMap<>();
    if (agentName != null) args.put("agent_name", agentName);
    return toList(invoke("events.agent_tools", args).path("tools"));
  }

  public List<JsonNode> getTools() { return getTools(null); }

  /** Executes one Rust-defined EventBus agent tool action. */
  public String runTool(String name, JsonNode arguments, String agentName) {
    Map<String, Object> args = new java.util.HashMap<>();
    args.put("handle", handle);
    args.put("name", name);
    args.put("arguments", arguments);
    if (agentName != null) args.put("agent_name", agentName);
    return invoke("events.tool_action", args).path("text").asText();
  }

  public JsonNode poll(String subscription, int limit) {
    return invoke("events.poll", Map.of("subscription", subscription, "limit", limit));
  }

  public JsonNode poll(String subscription) {
    return invoke("events.poll", Map.of("subscription", subscription));
  }

  public List<JsonNode> history() {
    return toList(invoke("events.history", Map.of("handle", handle)).path("events"));
  }

  public List<JsonNode> inbox(String agent, Boolean unreadOnly) {
    return inbox(agent, unreadOnly, null);
  }

  public List<JsonNode> inbox(String agent, Boolean unreadOnly, Double sinceTimestamp) {
    Map<String, Object> options = new java.util.HashMap<>();
    options.put("handle", handle);
    options.put("agent", agent);
    if (unreadOnly != null) options.put("unread_only", unreadOnly);
    if (sinceTimestamp != null) options.put("since_timestamp", sinceTimestamp);
    return toList(invoke("events.inbox", options).path("events"));
  }

  public List<JsonNode> inbox(String agent) {
    return inbox(agent, null);
  }

  public boolean unsubscribe(String subscription) {
    return invoke("events.unsubscribe", Map.of("subscription", subscription))
        .path("unsubscribed")
        .asBoolean();
  }

  public void clearHistory() {
    invoke("events.clear_history", Map.of("handle", handle));
  }

  @Override
  public void close() {
    if (closed) return;
    invoke("handle.close", Map.of("handle", handle));
    closed = true;
  }

  private List<JsonNode> toList(JsonNode values) {
    java.util.ArrayList<JsonNode> out = new java.util.ArrayList<>();
    values.forEach(item -> out.add(item.deepCopy()));
    return List.copyOf(out);
  }

  private JsonNode invoke(String operation, Map<String, ?> payload) {
    return client.invoke(operation, JSON.valueToTree(payload));
  }

}
