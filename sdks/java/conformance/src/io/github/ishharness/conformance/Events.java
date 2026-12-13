// Events.java is TEST-HARNESS GLUE, not SDK code. Adapters over the generated typed IshClient operations with the
// shapes the upstream runner calls. Each member builds the generated request record (J.req), runs it through
// IshClient.translate and returns the response as the JsonNode the runner reads.
package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import io.github.ishharness.*;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;

final class EventBus implements AutoCloseable {
  private final IshClient client;
  private final String handle;

  EventBus(IshClient client) {
    this.client = client;
    handle = J.translate(() -> client.eventsCreate()).handle();
  }

  JsonNode publish(String topic, JsonNode payload, String source) {
    return J.translate(() -> J.node(client.eventsPublish(J.req(EventsPublishRequest.class, "handle", handle, "topic", topic, "payload", payload, "source", source)))).path("event");
  }

  String subscribe(String pattern) {
    return J.translate(() -> J.node(client.eventsSubscribe(J.req(EventsSubscribeRequest.class, "handle", handle, "pattern", pattern)))).path("subscription").asText();
  }

  JsonNode poll(String subscription) {
    return poll(subscription, null);
  }

  JsonNode poll(String subscription, Integer limit) {
    return J.translate(() -> J.node(client.eventsPoll(J.req(EventsPollRequest.class, "subscription", subscription, "limit", limit))));
  }

  List<JsonNode> history() {
    return list(J.translate(() -> J.node(client.eventsHistory(J.req(EventsHistoryRequest.class, "handle", handle)))).path("events"));
  }

  List<JsonNode> inbox(String agent, Boolean unreadOnly, Double sinceTimestamp) {
    return list(J.translate(() -> J.node(client.eventsInbox(J.req(EventsInboxRequest.class,
        "handle", handle, "agent", agent, "unread_only", unreadOnly, "since_timestamp", sinceTimestamp)))).path("events"));
  }

  static List<JsonNode> list(JsonNode array) {
    List<JsonNode> items = new ArrayList<>();
    array.forEach(items::add);
    return items;
  }

  @Override
  public void close() {
    client.invoke("handle.close", Map.of("handle", handle));
  }
}

final class BoundedMailbox implements AutoCloseable {
  static final class Options {
    final Map<String, Object> values = new java.util.LinkedHashMap<>();

    Options maxQueueMessages(long value) { values.put("max_queue_messages", value); return this; }
    Options maxQueueBytes(long value) { values.put("max_queue_bytes", value); return this; }
    Options maxMessageBytes(long value) { values.put("max_message_bytes", value); return this; }
    Options maxTenantBacklogBytes(long value) { values.put("max_tenant_backlog_bytes", value); return this; }
  }

  private final IshClient client;
  private final String handle;

  BoundedMailbox(IshClient client) {
    this(client, new Options());
  }

  private BoundedMailbox(IshClient client, Options options) {
    this.client = client;
    handle = J.translate(() -> client.eventsMailboxCreate(
        J.JSON.convertValue(options.values, EventsMailboxCreateRequest.class))).handle();
  }

  static BoundedMailbox withOptions(IshClient client, Options options) {
    return new BoundedMailbox(client, options);
  }

  long send(String topic, JsonNode payload) {
    return J.translate(() -> J.node(client.eventsMailboxSend(J.req(EventsMailboxSendRequest.class, "handle", handle, "topic", topic, "payload", payload)))).path("sequence").asLong();
  }

  JsonNode stats() {
    return J.translate(() -> J.node(client.eventsMailboxStats(J.req(EventsMailboxStatsRequest.class, "handle", handle))));
  }

  Map<String, String> staticTelemetryTags(String messageClass, String status) {
    JsonNode tags = J.translate(() -> J.node(client.eventsMailboxTelemetryTags(
        J.req(EventsMailboxTelemetryTagsRequest.class, "message_class", messageClass, "status", status)))).path("tags");
    return Map.of("event_class", tags.path("event_class").asText(), "status", tags.path("status").asText());
  }

  @Override
  public void close() {
    client.invoke("handle.close", Map.of("handle", handle));
  }
}

final class Metrics implements AutoCloseable {
  private final IshClient client;
  private final String handle;

  Metrics(IshClient client) {
    this.client = client;
    handle = J.translate(() -> client.metricsCreate()).handle();
  }

  void recordCall(String entityType, Double durationMs) {
    J.translate(() -> client.metricsRecordCall(J.req(MetricsRecordCallRequest.class, "handle", handle, "entity_type", entityType, "duration_ms", durationMs)));
  }

  void recordError() {
    J.translate(() -> client.metricsRecordError(J.req(MetricsRecordErrorRequest.class, "handle", handle)));
  }

  void onLifecycle(JsonNode request) {
    J.translate(() -> client.metricsOnLifecycle(J.req(MetricsOnLifecycleRequest.class, "handle", handle, "request", request)));
  }

  JsonNode snapshot() {
    return J.translate(() -> J.node(client.metricsSnapshot(J.req(MetricsSnapshotRequest.class, "handle", handle))));
  }

  @Override
  public void close() {
    client.invoke("handle.close", Map.of("handle", handle));
  }
}

class OTelInterceptor implements AutoCloseable {
  record Options(String endpoint, String serviceName, Map<String, String> headers, String traceExportData, Boolean exportToMemory, Boolean disabled) {}

  private final IshClient client;
  private final String handle;

  OTelInterceptor(IshClient client, Options options) {
    this(client, options, null, null, null, false);
  }

  OTelInterceptor(IshClient client, Options options, String preset, String apiKey, String secretKey) {
    this(client, options, preset, apiKey, secretKey, false);
  }

  OTelInterceptor(IshClient client, Options options, String preset, String apiKey, String secretKey, boolean genai) {
    this.client = client;
    handle = J.translate(() -> client.otelExporterCreate(J.req(OtelExporterCreateRequest.class,
        "preset", preset, "endpoint", options.endpoint(), "headers", options.headers(), "api_key", apiKey, "secret_key", secretKey,
        "service_name", options.serviceName(), "trace_export_data", options.traceExportData(), "export_to_memory", options.exportToMemory(),
        "disabled", options.disabled(), "genai", genai ? Boolean.TRUE : null))).handle();
  }

  List<JsonNode> exportedSpans() {
    return EventBus.list(J.translate(() -> J.node(client.otelExporterSpans(J.req(OtelExporterSpansRequest.class, "handle", handle)))).path("spans"));
  }

  void onLifecycle(JsonNode request) {
    J.translate(() -> client.otelExporterOnLifecycle(J.req(OtelExporterOnLifecycleRequest.class, "handle", handle, "request", request)));
  }

  @Override
  public void close() {
    client.invoke("handle.close", Map.of("handle", handle));
  }
}

final class OTelGenAIInterceptor extends OTelInterceptor {
  OTelGenAIInterceptor(IshClient client, Options options) {
    super(client, options, null, null, null, true);
  }
}
