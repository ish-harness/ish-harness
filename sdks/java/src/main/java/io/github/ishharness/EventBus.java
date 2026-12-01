package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.ArrayList;
import java.util.IdentityHashMap;
import java.util.HashMap;
import java.util.concurrent.CompletionStage;
import java.util.concurrent.atomic.AtomicLong;
import java.util.function.Consumer;

/** Pollable event bus backed by the shared Rust event runtime. */
public final class EventBus implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String handle;
  private final Object callbackLock = new Object();
  private final Map<String, CallbackRegistration> callbackRegistrations = new HashMap<>();
  private final Map<String, AsyncEventHandler> callbacksById = new HashMap<>();
  private final IdentityHashMap<AsyncEventHandler, String> callbackIdsByIdentity = new IdentityHashMap<>();
  private final AtomicLong nextCallbackId = new AtomicLong();
  private boolean closed;

  public record EventBusEvent(String eventId, String topic, String source, JsonNode payload, double timestamp) {}
  public record EventDeliveryFailure(String eventId, String topic, String handler, String errorType, double timestamp) {}
  @FunctionalInterface public interface AsyncEventHandler { CompletionStage<?> onEvent(EventBusEvent event); }
  @FunctionalInterface public interface CallbackSubscription extends AutoCloseable { @Override void close(); }

  public EventBus(IshClient client, String topicGrammar) {
    this(client, topicGrammar, 128);
  }

  public EventBus(IshClient client, String topicGrammar, int diagnosticCapacity) {
    this.client = Objects.requireNonNull(client, "client");
    Map<String, Object> options = new java.util.HashMap<>();
    if (topicGrammar != null) options.put("grammar", topicGrammar);
    if (diagnosticCapacity != 128) options.put("diagnostic_capacity", diagnosticCapacity);
    this.handle = invoke("events.create", options).path("handle").asText();
  }

  public EventBus(IshClient client) {
    this(client, null);
  }

  public EventBus(IshClient client, int diagnosticCapacity) {
    this(client, null, diagnosticCapacity);
  }

  public String handle() {
    return handle;
  }

  public JsonNode publish(String topic, JsonNode payload, String source) {
    ensureOpen();
    Map<String, Object> options = new java.util.HashMap<>();
    options.put("handle", handle);
    options.put("topic", topic);
    options.put("payload", payload);
    if (source != null) options.put("source", source);
    JsonNode event = invoke("events.publish", options).path("event").deepCopy();
    deliverCallbacks(List.of(event));
    return event;
  }

  public JsonNode publish(String topic, JsonNode payload) {
    return publish(topic, payload, null);
  }

  public List<JsonNode> publishBatch(List<JsonNode> events, String source) {
    ensureOpen();
    Map<String, Object> options = new java.util.HashMap<>();
    options.put("handle", handle);
    options.put("events", events);
    if (source != null) options.put("source", source);
    JsonNode result = invoke("events.publish_batch", options);
    List<JsonNode> published = toList(result.path("events"));
    deliverCallbacks(published);
    return published;
  }

  public List<JsonNode> publishBatch(List<JsonNode> events) {
    return publishBatch(events, null);
  }

  public String subscribe(String pattern) {
    ensureOpen();
    Map<String, Object> options = new java.util.HashMap<>();
    options.put("handle", handle);
    if (pattern != null) options.put("pattern", pattern);
    return invoke("events.subscribe", options).path("subscription").asText();
  }

  public String subscribe() {
    return subscribe(null);
  }

  public CallbackSubscription subscribe(String pattern, Consumer<EventBusEvent> handler) {
    Objects.requireNonNull(handler, "handler");
    return subscribe(pattern, event -> {
      handler.accept(event);
      return java.util.concurrent.CompletableFuture.completedFuture(null);
    });
  }

  public CallbackSubscription subscribe(String pattern, AsyncEventHandler handler) {
    Objects.requireNonNull(handler, "handler");
    ensureOpen();
    String callbackId;
    synchronized (callbackLock) {
      callbackId = callbackIdsByIdentity.computeIfAbsent(
          handler, ignored -> "java-event-handler-" + nextCallbackId.incrementAndGet());
    }
    Map<String, Object> request = new java.util.HashMap<>();
    request.put("handle", handle);
    request.put("callback_id", callbackId);
    request.put("handler_label", "handler");
    if (pattern != null) request.put("pattern", pattern);
    String registrationId = invoke("events.callback.register", request)
        .path("registration_id").asText();
    CallbackRegistration registration = new CallbackRegistration(registrationId, callbackId, handler);
    synchronized (callbackLock) {
      callbackRegistrations.put(registrationId, registration);
      callbacksById.put(callbackId, handler);
    }
    return () -> {
      synchronized (callbackLock) {
        if (!callbackRegistrations.containsKey(registrationId)) return;
      }
      invoke("events.callback.unregister", Map.of("handle", handle, "registration_id", registrationId));
      synchronized (callbackLock) {
        callbackRegistrations.remove(registrationId);
        if (callbackRegistrations.values().stream().noneMatch(item -> item.callbackId.equals(callbackId))) {
          callbacksById.remove(callbackId);
          callbackIdsByIdentity.remove(handler);
        }
      }
    };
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
    ensureOpen();
    Map<String, Object> args = new java.util.HashMap<>();
    if (agentName != null) args.put("agent_name", agentName);
    return toList(invoke("events.agent_tools", args).path("tools"));
  }

  public List<JsonNode> getTools() { return getTools(null); }

  /** Executes one Rust-defined EventBus agent tool action. */
  public String runTool(String name, JsonNode arguments, String agentName) {
    ensureOpen();
    Map<String, Object> args = new java.util.HashMap<>();
    args.put("handle", handle);
    args.put("name", name);
    args.put("arguments", arguments);
    if (agentName != null) args.put("agent_name", agentName);
    return invoke("events.tool_action", args).path("text").asText();
  }

  public JsonNode poll(String subscription, int limit) {
    ensureOpen();
    return invoke("events.poll", Map.of("subscription", subscription, "limit", limit));
  }

  public JsonNode poll(String subscription) {
    ensureOpen();
    return invoke("events.poll", Map.of("subscription", subscription));
  }

  public List<JsonNode> history() {
    ensureOpen();
    return toList(invoke("events.history", Map.of("handle", handle)).path("events"));
  }

  public List<JsonNode> inbox(String agent, Boolean unreadOnly) {
    return inbox(agent, unreadOnly, null);
  }

  public List<JsonNode> inbox(String agent, Boolean unreadOnly, Double sinceTimestamp) {
    ensureOpen();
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
    ensureOpen();
    return invoke("events.unsubscribe", Map.of("subscription", subscription))
        .path("unsubscribed")
        .asBoolean();
  }

  public void clearHistory() {
    ensureOpen();
    invoke("events.clear_history", Map.of("handle", handle));
  }

  @Override
  public void close() {
    if (closed) return;
    synchronized (callbackLock) {
      callbackRegistrations.clear();
      callbacksById.clear();
      callbackIdsByIdentity.clear();
    }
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

  private void ensureOpen() {
    if (closed) throw new IllegalStateException("EventBus is closed");
  }

  private void deliverCallbacks(List<JsonNode> events) {
    for (JsonNode eventJson : events) {
      JsonNode rawPayload = eventJson.path("payload");
        JsonNode payload = rawPayload;
        if (rawPayload.isTextual()) {
          try { payload = JSON.readTree(rawPayload.asText()); }
          catch (Exception ignored) { payload = rawPayload; }
        }
      EventBusEvent event = new EventBusEvent(eventJson.path("event_id").asText(), eventJson.path("topic").asText(),
            eventJson.path("source").asText(), payload.deepCopy(), eventJson.path("timestamp").asDouble());
      JsonNode plan = invoke("events.callback.plan", Map.of("handle", handle, "topic", event.topic()));
      for (JsonNode planned : plan.path("callbacks")) {
        String callbackId = planned.path("callback_id").asText();
        String handlerLabel = planned.path("handler_label").asText();
        AsyncEventHandler handler;
        synchronized (callbackLock) { handler = callbacksById.get(callbackId); }
        if (handler == null) continue;
        try {
          CompletionStage<?> pending = handler.onEvent(event);
          if (pending != null) pending.whenComplete((value, error) -> {
            if (error != null) recordDeliveryFailure(event, handlerLabel);
          });
        } catch (Throwable error) { recordDeliveryFailure(event, handlerLabel); }
      }
    }
  }

  private void recordDeliveryFailure(EventBusEvent event, String handlerLabel) {
    invoke("events.callback.failure", Map.of("handle", handle, "event_id", event.eventId(),
        "topic", event.topic(), "handler_label", handlerLabel));
  }

  private record CallbackRegistration(String registrationId, String callbackId, AsyncEventHandler handler) {}
}
