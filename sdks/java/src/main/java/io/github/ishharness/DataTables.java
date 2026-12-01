package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.UUID;

/** Content-addressed object and blob tables backed by Rust. */
public final class DataTables {
  private DataTables() {}

  /** Process-local object identity store; values remain in the Java host. */
  public static final class HostObjectTable {
    private final Map<String, Object> values = new LinkedHashMap<>();

    public synchronized int size() {
      return values.size();
    }

    public synchronized String store(Object value) {
      return store(value, null);
    }

    public synchronized String store(Object value, String refId) {
      String id =
          refId == null || refId.isEmpty()
              ? UUID.randomUUID().toString().replace("-", "")
              : refId.startsWith("$REF:") ? refId.substring(5) : refId;
      values.put(id, value);
      return "$REF:" + id;
    }

    @SuppressWarnings("unchecked")
    public synchronized <T> T get(String reference, T defaultValue) {
      String id = normalize(reference);
      return (T) (values.containsKey(id) ? values.get(id) : defaultValue);
    }

    public synchronized Object get(String reference) {
      return get(reference, null);
    }

    public synchronized boolean contains(String reference) {
      return values.containsKey(normalize(reference));
    }

    public synchronized boolean delete(String reference) {
      String id = normalize(reference);
      if (!values.containsKey(id)) return false;
      values.remove(id);
      return true;
    }

    public synchronized void clear() {
      values.clear();
    }

    private static String normalize(String reference) {
      return reference.startsWith("$REF:") ? reference.substring(5) : reference;
    }
  }

  public static final class ObjectTable implements AutoCloseable {
    private static final ObjectMapper JSON = new ObjectMapper();
    private final IshClient client;
    private final String handle;
    private boolean closed;

    public ObjectTable(IshClient client) {
      this.client = Objects.requireNonNull(client, "client");
      this.handle = invoke("data.object.create", Map.of()).path("handle").asText();
      if (handle.isBlank())
        throw new IshClient.IshException("Rust did not return an object table handle");
    }

    public String getHandle() {
      ensureOpen();
      return handle;
    }

    public int size() {
      ensureOpen();
      return invoke("data.object.len", Map.of("handle", handle)).path("count").asInt();
    }

    public String store(String text) {
      return store(text.getBytes(StandardCharsets.UTF_8));
    }

    public String store(byte[] bytes) {
      ensureOpen();
      List<Integer> values = new ArrayList<>(bytes.length);
      for (byte value : bytes) values.add(Byte.toUnsignedInt(value));
      return invoke("data.object.store", Map.of("handle", handle, "bytes", values))
          .path("reference")
          .asText();
    }

    public byte[] get(String reference) {
      ensureOpen();
      JsonNode storedBytes = invoke("data.object.get", Map.of("handle", handle, "reference", reference)).path("bytes");
      if (storedBytes.isNull()) return null;
      List<Integer> values = new ArrayList<>();
      storedBytes.forEach(item -> values.add(item.asInt()));
      byte[] bytes = new byte[values.size()];
      for (int i = 0; i < bytes.length; i++) bytes[i] = (byte) (int) values.get(i);
      return bytes;
    }

    public String getString(String reference) {
      ensureOpen();
      JsonNode text = invoke("data.object.get_str", Map.of("handle", handle, "reference", reference)).path("text");
      return text.isNull() ? null : text.asText();
    }

    public boolean contains(String reference) {
      ensureOpen();
      return invoke("data.object.contains", Map.of("handle", handle, "reference", reference))
          .path("contains")
          .asBoolean();
    }

    public void clear() {
      ensureOpen();
      invoke("data.object.clear", Map.of("handle", handle));
    }

    public boolean delete(String reference) {
      ensureOpen();
      return invoke("data.object.delete", Map.of("handle", handle, "reference", reference))
          .path("deleted")
          .asBoolean();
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
      if (closed) throw new IllegalStateException("ObjectTable is closed");
    }
  }

  public record BlobData(String reference, JsonNode metadata) {}

  public static final class BlobTable implements AutoCloseable {
    private static final ObjectMapper JSON = new ObjectMapper();
    private final IshClient client;
    private final String handle;
    private boolean closed;

    public BlobTable(IshClient client) {
      this(client, null, null);
    }

    public BlobTable(IshClient client, String directory) {
      this(client, directory, null);
    }

    public BlobTable(IshClient client, String directory, Long cacheCapacityBytes) {
      this.client = Objects.requireNonNull(client, "client");
      Map<String, Object> payload = new LinkedHashMap<>();
      if (directory != null) payload.put("directory", directory);
      if (cacheCapacityBytes != null) payload.put("cache_capacity_bytes", cacheCapacityBytes);
      this.handle = invoke("data.blob.create", payload).path("handle").asText();
      if (handle.isBlank())
        throw new IshClient.IshException("Rust did not return a blob table handle");
    }

    /** Returns the Rust handle for sharing this table with an agent run. */
    public String getHandle() {
      ensureOpen();
      return handle;
    }

    public BlobData store(String text, String mimeType, String filename) {
      ensureOpen();
      Map<String, Object> payload = new LinkedHashMap<>();
      payload.put("text", text);
      payload.put("mime_type", mimeType);
      if (filename != null) payload.put("filename", filename);
      return storePayload(payload);
    }

    public BlobData store(String text) {
      return store(text, null, null);
    }

    public BlobData store(byte[] bytes, String mimeType, String filename) {
      ensureOpen();
      List<Integer> values = new ArrayList<>(bytes.length);
      for (byte value : bytes) values.add(Byte.toUnsignedInt(value));
      Map<String, Object> payload = new LinkedHashMap<>();
      payload.put("bytes", values);
      payload.put("mime_type", mimeType);
      if (filename != null) payload.put("filename", filename);
      return storePayload(payload);
    }

    public BlobData store(byte[] bytes) {
      return store(bytes, "application/octet-stream", null);
    }

    private BlobData storePayload(Map<String, ?> values) {
      Map<String, Object> payload = new LinkedHashMap<>(values);
      payload.put("handle", handle);
      JsonNode result = invoke("data.blob.store", payload);
      return new BlobData(result.path("reference").asText(), result.path("metadata"));
    }

    public byte[] get(String reference) {
      ensureOpen();
      List<Integer> values = new ArrayList<>();
      invoke("data.blob.get", Map.of("handle", handle, "reference", reference))
          .path("bytes")
          .forEach(item -> values.add(item.asInt()));
      byte[] bytes = new byte[values.size()];
      for (int i = 0; i < bytes.length; i++) bytes[i] = (byte) (int) values.get(i);
      return bytes;
    }

    public JsonNode metadata(String reference) {
      ensureOpen();
      return invoke("data.blob.metadata", Map.of("handle", handle, "reference", reference))
          .path("metadata");
    }

    public boolean contains(String reference) {
      ensureOpen();
      return invoke("data.blob.contains", Map.of("handle", handle, "reference", reference))
          .path("contains")
          .asBoolean();
    }

    public String getPath(String reference) {
      ensureOpen();
      return invoke("data.blob.path", Map.of("handle", handle, "reference", reference))
          .path("path")
          .asText();
    }

    public byte[] resolve(String reference) {
      return get(reference);
    }

    public JsonNode cacheStats() {
      ensureOpen();
      return invoke("data.blob.cache_stats", Map.of("handle", handle));
    }

    public void clear() {
      ensureOpen();
      invoke("data.blob.clear", Map.of("handle", handle));
    }

    public static boolean isBlobHandle(String reference) {
      return reference != null && reference.startsWith("$BLOB:");
    }

    public boolean delete(String reference) {
      ensureOpen();
      return invoke("data.blob.delete", Map.of("handle", handle, "reference", reference))
          .path("deleted")
          .asBoolean();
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
      if (closed) throw new IllegalStateException("BlobTable is closed");
    }
  }
}
