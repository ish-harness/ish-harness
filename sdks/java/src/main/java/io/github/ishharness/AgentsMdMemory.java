package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.Map;
import java.util.Objects;

/** AGENTS.md memory backed by the shared Rust implementation. */
public final class AgentsMdMemory implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String handle;
  private boolean closed;

  /**
   * Opens AGENTS.md memory using the conventional file name.
   *
   * @param client shared runtime client
   */
  public AgentsMdMemory(IshClient client) {
    this(client, null);
  }

  /**
   * Opens shared Rust-backed memory for the specified document path.
   *
   * @param client shared runtime client
   * @param path document path
   */
  public AgentsMdMemory(IshClient client, String path) {
    this.client = Objects.requireNonNull(client, "client");
    Map<String, Object> options = new java.util.LinkedHashMap<>();
    if (path != null && !path.isEmpty()) options.put("path", path);
    this.handle = invoke("agents_md.create", options).path("handle").asText();
    if (handle.isBlank())
      throw new IshClient.IshException("Rust did not return an AGENTS.md handle");
  }

  /**
   * Returns the current document content.
   *
   * @return the current document contents
   */
  public String load() {
    ensureOpen();
    return invoke("agents_md.load", Map.of("handle", handle)).path("content").asText();
  }

  /**
   * Appends content to the document.
   *
   * @param content content to append
   */
  public void append(String content) {
    ensureOpen();
    invoke("agents_md.append", Map.of("handle", handle, "content", content));
  }

  /**
   * Records a pitfall together with the context in which it occurred.
   *
   * @param pitfall pitfall text
   * @param context pitfall context
   */
  public void appendPitfall(String pitfall, String context) {
    ensureOpen();
    invoke(
        "agents_md.append_pitfall",
        Map.of("handle", handle, "pitfall", pitfall, "context", context));
  }

  /**
   * Records a pitfall without additional context.
   *
   * @param pitfall pitfall text
   */
  public void appendPitfall(String pitfall) {
    appendPitfall(pitfall, "");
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
    if (closed) throw new IllegalStateException("AgentsMdMemory is closed");
  }
}
