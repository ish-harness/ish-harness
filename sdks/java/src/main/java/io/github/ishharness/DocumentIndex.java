package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** A standalone Rust index for an immutable document source. */
public final class DocumentIndex implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();

  private final IshClient client;
  private final String handle;

  public DocumentIndex(IshClient client, String source) {
    this(client, source, null);
  }

  public DocumentIndex(IshClient client, String source, String formatHint) {
    this.client = Objects.requireNonNull(client, "client");
    var request = JSON.createObjectNode().put("source", source);
    if (formatHint != null) request.put("format_hint", formatHint);
    this.handle = client.invoke("document_index.create", request).path("handle").asText();
  }

  public String inspect() {
    return client.invoke("document_index.inspect", request()).path("output").asText();
  }

  public String search(String query) {
    return search(query, null);
  }

  public String search(String query, Integer limit) {
    var request = request().put("query", query);
    if (limit != null) request.put("limit", limit);
    return client.invoke("document_index.search", request).path("output").asText();
  }

  public String compare(List<Map<String, String>> queries) {
    return compare(queries, null);
  }

  public String compare(List<Map<String, String>> queries, Integer limitEach) {
    var request = request();
    request.set("queries", JSON.valueToTree(queries));
    if (limitEach != null) request.put("limit_each", limitEach);
    return client.invoke("document_index.compare", request).path("output").asText();
  }

  public String read() {
    return read(null, null, null, null);
  }

  public String read(Integer startLine, Integer endLine, String path, Boolean full) {
    var request = request();
    if (startLine != null) request.put("start_line", startLine);
    if (endLine != null) request.put("end_line", endLine);
    if (path != null) request.put("path", path);
    if (full != null) request.put("full", full);
    return client.invoke("document_index.read", request).path("output").asText();
  }

  public JsonNode stats() {
    return client.invoke("document_index.stats", request());
  }

  @Override
  public void close() {
    client.invoke("handle.close", request());
  }

  private ObjectNode request() {
    return JSON.createObjectNode().put("handle", handle);
  }

}
