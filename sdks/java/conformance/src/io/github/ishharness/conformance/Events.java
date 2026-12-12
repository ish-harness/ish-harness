// Events.java is TEST-HARNESS GLUE, not SDK code. Adapters over the generated typed handles (EventsHandle,
// EventsMailboxHandle, MetricsHandle, OtelExporterHandle) with the shapes the upstream runner calls. Each member builds the
// generated request record (J.req), runs it through IshClient.translate (so a Rust error is an IshClient.IshException) and
// returns the response as the JsonNode the runner reads.
package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import io.github.ishharness.*;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;

final class EventBus implements AutoCloseable {
  private final IshClient client;
  private final EventsHandle handle;

  EventBus(IshClient client) {
    this.client = client;
    handle = J.translate(() -> client.ops().eventsCreateHandle());
  }

  JsonNode publish(String topic, JsonNode payload, String source) {
    return J.translate(() -> J.node(handle.publish(J.req(EventsPublishRequest.class, "topic", topic, "payload", payload, "source", source)))).path("event");
  }

  String subscribe(String pattern) {
    return J.translate(() -> J.node(handle.subscribe(J.req(EventsSubscribeRequest.class, "pattern", pattern)))).path("subscription").asText();
  }

  JsonNode poll(String subscription) {
    return poll(subscription, null);
  }

  JsonNode poll(String subscription, Integer limit) {
    return J.translate(() -> J.node(client.ops().eventsPoll(J.req(EventsPollRequest.class, "subscription", subscription, "limit", limit))));
  }

  List<JsonNode> history() {
    return list(J.translate(() -> J.node(handle.history())).path("events"));
  }

  List<JsonNode> inbox(String agent, Boolean unreadOnly, Double sinceTimestamp) {
    return list(J.translate(() -> J.node(handle.inbox(J.req(EventsInboxRequest.class,
        "agent", agent, "unread_only", unreadOnly, "since_timestamp", sinceTimestamp)))).path("events"));
  }

  static List<JsonNode> list(JsonNode array) {
    List<JsonNode> items = new ArrayList<>();
    array.forEach(items::add);
    return items;
  }

  @Override
  public void close() {
    handle.close();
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
  private final EventsMailboxHandle handle;

  BoundedMailbox(IshClient client) {
    this(client, new Options());
  }

  private BoundedMailbox(IshClient client, Options options) {
    this.client = client;
    handle = J.translate(() -> client.ops().eventsMailboxCreateHandle(
        IshJson.MAPPER.convertValue(options.values, EventsMailboxCreateRequest.class)));
  }

  static BoundedMailbox withOptions(IshClient client, Options options) {
    return new BoundedMailbox(client, options);
  }

  long send(String topic, JsonNode payload) {
    return J.translate(() -> J.node(handle.send(J.req(EventsMailboxSendRequest.class, "topic", topic, "payload", payload)))).path("sequence").asLong();
  }

  JsonNode stats() {
    return J.translate(() -> J.node(handle.stats()));
  }

  Map<String, String> staticTelemetryTags(String messageClass, String status) {
    JsonNode tags = J.translate(() -> J.node(client.ops().eventsMailboxTelemetryTags(
        J.req(EventsMailboxTelemetryTagsRequest.class, "message_class", messageClass, "status", status)))).path("tags");
    return Map.of("event_class", tags.path("event_class").asText(), "status", tags.path("status").asText());
  }

  @Override
  public void close() {
    handle.close();
  }
}

final class Metrics implements AutoCloseable {
  private final MetricsHandle handle;

  Metrics(IshClient client) {
    handle = J.translate(() -> client.ops().metricsCreateHandle());
  }

  void recordCall(String entityType, Double durationMs) {
    J.translate(() -> handle.recordCall(J.req(MetricsRecordCallRequest.class, "entity_type", entityType, "duration_ms", durationMs)));
  }

  void recordError() {
    J.translate(() -> handle.recordError());
  }

  void onLifecycle(JsonNode request) {
    J.translate(() -> handle.onLifecycle(J.req(MetricsOnLifecycleRequest.class, "request", request)));
  }

  JsonNode snapshot() {
    return J.translate(() -> J.node(handle.snapshot()));
  }

  @Override
  public void close() {
    handle.close();
  }
}

class OTelInterceptor implements AutoCloseable {
  record Options(String endpoint, String serviceName, Map<String, String> headers, String traceExportData, Boolean exportToMemory, Boolean disabled) {}

  private final OtelExporterHandle handle;

  OTelInterceptor(IshClient client, Options options) {
    this(client, options, null, null, null, false);
  }

  OTelInterceptor(IshClient client, Options options, String preset, String apiKey, String secretKey) {
    this(client, options, preset, apiKey, secretKey, false);
  }

  OTelInterceptor(IshClient client, Options options, String preset, String apiKey, String secretKey, boolean genai) {
    handle = J.translate(() -> client.ops().otelExporterCreateHandle(J.req(OtelExporterCreateRequest.class,
        "preset", preset, "endpoint", options.endpoint(), "headers", options.headers(), "api_key", apiKey, "secret_key", secretKey,
        "service_name", options.serviceName(), "trace_export_data", options.traceExportData(), "export_to_memory", options.exportToMemory(),
        "disabled", options.disabled(), "genai", genai ? Boolean.TRUE : null)));
  }

  List<JsonNode> exportedSpans() {
    return EventBus.list(J.translate(() -> J.node(handle.spans())).path("spans"));
  }

  void onLifecycle(JsonNode request) {
    J.translate(() -> handle.onLifecycle(J.req(OtelExporterOnLifecycleRequest.class, "request", request)));
  }

  @Override
  public void close() {
    handle.close();
  }
}

final class OTelGenAIInterceptor extends OTelInterceptor {
  OTelGenAIInterceptor(IshClient client, Options options) {
    super(client, options, null, null, null, true);
  }
}
