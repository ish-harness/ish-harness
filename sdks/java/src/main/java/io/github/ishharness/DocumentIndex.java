package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Standalone Rust-backed progressive index for one document. */
public final class DocumentIndex implements AutoCloseable {
  private final ContextStore context;
  private final String key;

  public DocumentIndex(IshClient client, String source) {
    Objects.requireNonNull(client, "client");
    Objects.requireNonNull(source, "source");
    this.context = new ContextStore(client);
    this.key = "document";
    context.set(this.key, source);
  }

  public String inspect() {
    return context.inspectDocument(key);
  }

  public String search(String query) {
    return search(query, 6);
  }

  public String search(String query, int limit) {
    return context.searchDocument(key, query, limit);
  }

  public String compare(List<Map<String, String>> queries) {
    return compare(queries, 1);
  }

  public String compare(List<Map<String, String>> queries, int limitEach) {
    return context.compareDocument(key, queries, limitEach);
  }

  public String read() {
    return read(1, null, null, false);
  }

  public String read(int startLine, Integer endLine, String path, boolean full) {
    return context.readDocument(key, startLine, endLine, path, full);
  }

  public JsonNode stats() {
    return context.documentStats(key);
  }

  @Override
  public void close() {
    context.close();
  }
}
