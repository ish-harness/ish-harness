package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.Map;
import java.util.Objects;

/** SQLite-backed mailbox with Rust-managed leases and acknowledgements. */
public final class DurableMailbox implements AutoCloseable {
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

    public Options tenantId(String value) {
      values.put("tenant_id", Objects.requireNonNull(value, "tenantId"));
      return this;
    }
  }

  /** Opens a mailbox with only the supplied quota fields overridden. */
  public static DurableMailbox withOptions(IshClient client, String path, Options options) {
    Map<String, Object> values = new java.util.HashMap<>();
    values.put("path", Objects.requireNonNull(path, "path"));
    if (options != null) values.putAll(options.values);
    return new DurableMailbox(client, values);
  }

  private DurableMailbox(IshClient client, Map<String, ?> options) {
    this.client = Objects.requireNonNull(client, "client");
    this.handle = invoke("events.durable_mailbox.open", options).path("handle").asText();
  }

  public DurableMailbox(
      IshClient client,
      String path,
      int maxQueueMessages,
      long maxQueueBytes,
      long maxMessageBytes,
      long maxTenantBacklogBytes) {
    this(
        client,
        path,
        maxQueueMessages,
        maxQueueBytes,
        maxMessageBytes,
        maxTenantBacklogBytes,
        null);
  }

  public DurableMailbox(
      IshClient client,
      String path,
      int maxQueueMessages,
      long maxQueueBytes,
      long maxMessageBytes,
      long maxTenantBacklogBytes,
      String tenantId) {
    this.client = Objects.requireNonNull(client, "client");
    Map<String, Object> options = new java.util.HashMap<>();
    options.put("path", path);
    options.put("max_queue_messages", maxQueueMessages);
    options.put("max_queue_bytes", maxQueueBytes);
    options.put("max_message_bytes", maxMessageBytes);
    options.put("max_tenant_backlog_bytes", maxTenantBacklogBytes);
    if (tenantId != null) options.put("tenant_id", tenantId);
    this.handle = invoke("events.durable_mailbox.open", options).path("handle").asText();
  }

  public DurableMailbox(IshClient client, String path) {
    this(client, path, (String) null);
  }

  public DurableMailbox(IshClient client, String path, String tenantId) {
    this.client = Objects.requireNonNull(client, "client");
    Map<String, Object> options = new java.util.HashMap<>();
    options.put("path", path);
    if (tenantId != null) options.put("tenant_id", tenantId);
    this.handle = invoke("events.durable_mailbox.open", options).path("handle").asText();
  }

  public String handle() {
    return handle;
  }

  public long send(String topic, JsonNode payload) {
    ensureOpen();
    return invoke(
            "events.durable_mailbox.send",
            Map.of("handle", handle, "topic", topic, "payload", payload))
        .path("sequence")
        .asLong();
  }

  public JsonNode pop() {
    ensureOpen();
    JsonNode message =
        invoke("events.durable_mailbox.pop", Map.of("handle", handle)).get("message");
    return message == null || message.isNull() ? null : message.deepCopy();
  }

  public JsonNode claim(double leaseSeconds) {
    ensureOpen();
    JsonNode claim =
        invoke(
                "events.durable_mailbox.claim",
                Map.of("handle", handle, "lease_seconds", leaseSeconds))
            .get("claim");
    return claim == null || claim.isNull() ? null : claim.deepCopy();
  }

  public JsonNode claim() {
    ensureOpen();
    JsonNode value = invoke("events.durable_mailbox.claim", Map.of("handle", handle)).get("claim");
    return value == null || value.isNull() ? null : value.deepCopy();
  }

  public boolean ack(long sequence, String leaseToken) {
    ensureOpen();
    return invoke(
            "events.durable_mailbox.ack",
            Map.of("handle", handle, "seq", sequence, "lease_token", leaseToken))
        .path("acknowledged")
        .asBoolean();
  }

  public JsonNode stats() {
    ensureOpen();
    return invoke("events.durable_mailbox.stats", Map.of("handle", handle));
  }

  @Override
  public void close() {
    if (closed) return;
    invoke("events.durable_mailbox.close", Map.of("handle", handle));
    closed = true;
  }

  private JsonNode invoke(String operation, Map<String, ?> payload) {
    return client.invoke(operation, JSON.valueToTree(payload));
  }

  private void ensureOpen() {
    if (closed) throw new IllegalStateException("DurableMailbox is closed");
  }
}
