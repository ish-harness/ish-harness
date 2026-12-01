package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Scoped memory backed by the shared Rust memory store. */
public final class MemoryStore implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();

  public record MemoryEntry(String scope, String key, String content) {}

  public record SearchResult(List<MemoryEntry> entries, String promptBlock) {}

  private final IshClient client;
  private final String handle;
  private boolean closed;

  public MemoryStore(IshClient client) {
    this(client, null);
  }

  public MemoryStore(IshClient client, String defaultScope) {
    this.client = Objects.requireNonNull(client, "client");
    Map<String, Object> options = new LinkedHashMap<>();
    if (defaultScope != null) options.put("default_scope", defaultScope);
    this.handle = client.invoke("memory.create", JSON.valueToTree(options)).path("handle").asText();
    if (handle.isBlank()) throw new IshClient.IshException("Rust did not return a memory handle");
  }

  /** Creates a memory store whose entries persist in the supplied persistence store. */
  public MemoryStore(
      IshClient client, PersistenceStore persistence, String namespace, String defaultScope) {
    this.client = Objects.requireNonNull(client, "client");
    Objects.requireNonNull(persistence, "persistence");
    Map<String, Object> options = new LinkedHashMap<>();
    options.put("persistence_handle", persistence.handle());
    options.put("namespace", namespace);
    if (defaultScope != null) options.put("default_scope", defaultScope);
    this.handle = client.invoke("memory.create", JSON.valueToTree(options)).path("handle").asText();
    if (handle.isBlank()) throw new IshClient.IshException("Rust did not return a memory handle");
  }

  public MemoryStore(IshClient client, PersistenceStore persistence, String namespace) {
    this(client, persistence, namespace, null);
  }

  public void store(String key, String content) {
    store(key, content, null);
  }

  public void store(String key, String content, String scope) {
    ensureOpen();
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("key", key);
    payload.put("content", content);
    if (scope != null) payload.put("scope", scope);
    invoke("memory.store", payload);
  }

  public String get(String key) {
    return get(key, null);
  }

  public String get(String key, String scope) {
    ensureOpen();
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("key", key);
    if (scope != null) payload.put("scope", scope);
    JsonNode value = invoke("memory.get", payload).get("value");
    return value == null || value.isNull() ? null : value.asText();
  }

  public SearchResult search(String query) {
    return search(query, null);
  }

  public SearchResult search(String query, String scope) {
    ensureOpen();
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("query", query);
    if (scope != null) payload.put("scope", scope);
    JsonNode result = invoke("memory.search", payload);
    List<MemoryEntry> entries = new ArrayList<>();
    result
        .path("results")
        .forEach(
            item ->
                entries.add(
                    new MemoryEntry(
                        item.path("scope").asText(),
                        item.path("key").asText(),
                        item.path("content").asText())));
    return new SearchResult(List.copyOf(entries), result.path("prompt_block").asText());
  }

  public String recallFormatted(String query) {
    return recallFormatted(query, null);
  }

  public String recallFormatted(String query, String scope) {
    ensureOpen();
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("query", query);
    if (scope != null) payload.put("scope", scope);
    return invoke("memory.recall", payload).path("text").asText();
  }

  public String systemPromptBlock() {
    ensureOpen();
    return invoke("memory.prompt", Map.of("handle", handle)).path("prompt_block").asText();
  }

  public void clear() {
    ensureOpen();
    invoke("memory.clear", Map.of("handle", handle));
  }

  /** Adds Rust-owned recall and persistence tools to an agent request. */
  public IshClient.AgentRequest attachTools(IshClient.AgentRequest request) {
    ensureOpen();
    Objects.requireNonNull(request, "request");
    invoke("memory.agent_tools", Map.of("handle", handle))
        .path("tools")
        .forEach(request::operationTool);
    return request;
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
    if (closed) throw new IllegalStateException("MemoryStore is closed");
  }
}
