package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.Map;
import java.util.Objects;

/** Bounded in-memory mailbox with Rust quota and overflow enforcement. */
public final class BoundedMailbox implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String handle;
  private boolean closed;

  /** Optional Rust-owned quota overrides; unset values use Rust defaults. */
  public static final class Options {
    private final Map<String, Object> values = new java.util.HashMap<>();

    public Options maxQueueMessages(int value) {
      values.put("max_queue_messages", value);
      return this;
    }

    public Options maxQueueBytes(long value) {
      values.put("max_queue_bytes", value);
      return this;
    }

    public Options maxMessageBytes(long value) {
      values.put("max_message_bytes", value);
      return this;
    }

    public Options maxTenantBacklogBytes(long value) {
      values.put("max_tenant_backlog_bytes", value);
      return this;
    }

    public Options overflowPolicy(String value) {
      values.put("overflow_policy", Objects.requireNonNull(value, "overflowPolicy"));
      return this;
    }

    public Options tenantId(String value) {
      values.put("tenant_id", Objects.requireNonNull(value, "tenantId"));
      return this;
    }
  }

  /** Creates a mailbox with only the supplied quota fields overridden. */
  public static BoundedMailbox withOptions(IshClient client, Options options) {
    return new BoundedMailbox(client, options == null ? Map.of() : options.values);
  }

  private BoundedMailbox(IshClient client, Map<String, ?> options) {
    this.client = Objects.requireNonNull(client, "client");
    this.handle = invoke("events.mailbox.create", options).path("handle").asText();
  }

  public BoundedMailbox(
      IshClient client,
      int maxQueueMessages,
      long maxQueueBytes,
      long maxMessageBytes,
      long maxTenantBacklogBytes,
      String overflowPolicy) {
    this(
        client,
        maxQueueMessages,
        maxQueueBytes,
        maxMessageBytes,
        maxTenantBacklogBytes,
        overflowPolicy,
        null);
  }

  public BoundedMailbox(
      IshClient client,
      int maxQueueMessages,
      long maxQueueBytes,
      long maxMessageBytes,
      long maxTenantBacklogBytes,
      String overflowPolicy,
      String tenantId) {
    this.client = Objects.requireNonNull(client, "client");
    Map<String, Object> options = new java.util.HashMap<>();
    options.put("max_queue_messages", maxQueueMessages);
    options.put("max_queue_bytes", maxQueueBytes);
    options.put("max_message_bytes", maxMessageBytes);
    options.put("max_tenant_backlog_bytes", maxTenantBacklogBytes);
    options.put("overflow_policy", overflowPolicy);
    if (tenantId != null) options.put("tenant_id", tenantId);
    this.handle = invoke("events.mailbox.create", options).path("handle").asText();
  }

  public BoundedMailbox(IshClient client) {
    this(client, (String) null);
  }

  public BoundedMailbox(IshClient client, String tenantId) {
    this.client = Objects.requireNonNull(client, "client");
    Map<String, Object> options = new java.util.HashMap<>();
    if (tenantId != null) options.put("tenant_id", tenantId);
    this.handle = invoke("events.mailbox.create", options).path("handle").asText();
  }

  public String handle() {
    return handle;
  }

  public long send(String topic, JsonNode payload, String messageClass) {
    ensureOpen();
    return invoke(
            "events.mailbox.send",
            Map.of(
                "handle",
                handle,
                "topic",
                topic,
                "payload",
                payload,
                "message_class",
                messageClass))
        .path("sequence")
        .asLong();
  }

  public long send(String topic, JsonNode payload) {
    return send(topic, payload, "BestEffortTelemetry");
  }

  public JsonNode pop() {
    ensureOpen();
    JsonNode message = invoke("events.mailbox.pop", Map.of("handle", handle)).get("message");
    return message == null || message.isNull() ? null : message.deepCopy();
  }

  public JsonNode stats() {
    ensureOpen();
    return invoke("events.mailbox.stats", Map.of("handle", handle));
  }

  public java.util.List<JsonNode> drainDeliveryGaps() {
    ensureOpen();
    java.util.ArrayList<JsonNode> gaps = new java.util.ArrayList<>();
    invoke("events.mailbox.delivery_gaps", Map.of("handle", handle))
        .path("delivery_gaps")
        .forEach(item -> gaps.add(item.deepCopy()));
    return java.util.List.copyOf(gaps);
  }

  public Map<String, String> staticTelemetryTags(String messageClass, String status) {
    ensureOpen();
    JsonNode tags =
        invoke(
                "events.mailbox.telemetry_tags",
                Map.of("message_class", messageClass, "status", status))
            .path("tags");
    return Map.of(
        "event_class", tags.path("event_class").asText(), "status", tags.path("status").asText());
  }

  @Override
  public void close() {
    if (closed) return;
    invoke("handle.close", Map.of("handle", handle));
    closed = true;
  }

  private JsonNode invoke(String operation, Map<String, ?> payload) {
    return client.invoke(operation, JSON.valueToTree(payload));
  }

  private void ensureOpen() {
    if (closed) throw new IllegalStateException("BoundedMailbox is closed");
  }
}
