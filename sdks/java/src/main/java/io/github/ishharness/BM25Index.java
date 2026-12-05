package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Rust-owned BM25 retrieval with document metadata stored beside the corpus. */
public final class BM25Index implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();

  public record Hit(int documentId, double score, JsonNode metadata) {}

  private final IshClient client;
  private final String handle;
  private boolean closed;

  public BM25Index(IshClient client) {
    this(client, JSON.createObjectNode());
  }

  public BM25Index(IshClient client, double k1, double b) {
    this(client, JSON.valueToTree(Map.of("k1", k1, "b", b)));
  }

  private BM25Index(IshClient client, JsonNode options) {
    this.client = Objects.requireNonNull(client, "client");
    this.handle =
        client
            .invoke("bm25.create", options)
            .path("handle")
            .asText();
    if (handle.isBlank()) throw new IshClient.IshException("Rust did not return a BM25 handle");
  }

  public int documentCount() {
    return invoke("bm25.num_docs", Map.of("handle", handle)).path("num_docs").asInt();
  }

  public List<String> tokenize(String text) {
    List<String> result = new ArrayList<>();
    invoke("bm25.tokenize", Map.of("text", text)).path("tokens").forEach(token -> result.add(token.asText()));
    return List.copyOf(result);
  }

  public int addDocument(String text) {
    return addDocument(text, null);
  }

  public int addDocument(String text, Object metadataValue) {
    var payload = JSON.createObjectNode();
    payload.put("handle", handle);
    payload.put("text", text);
    payload.set("metadata", metadataValue == null ? JSON.nullNode() : JSON.valueToTree(metadataValue));
    return client.invoke("bm25.add", payload).path("doc_id").asInt();
  }

  public List<Hit> search(String query) {
    return searchResults(invoke("bm25.search", Map.of("handle", handle, "query", query)));
  }

  public List<Hit> search(String query, int topK) {
    return searchResults(
        invoke("bm25.search", Map.of("handle", handle, "query", query, "top_k", topK)));
  }

  private List<Hit> searchResults(JsonNode response) {
    List<Hit> hits = new ArrayList<>();
    response.path("results")
        .forEach(
            item -> {
              int id = item.path("doc_id").asInt();
              hits.add(new Hit(id, item.path("score").asDouble(), item.path("metadata")));
            });
    return List.copyOf(hits);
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


}
