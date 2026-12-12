// ContextStore.java is TEST-HARNESS GLUE, not SDK code. Positional adapter over the generated ContextStore facade and the
// typed context file/tool operations, with the shapes the upstream runner calls. Each member builds the generated request
// record (J.req) and returns the response reshaped to what the runner reads; none of them decides anything.
package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import io.github.ishharness.*;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;

public final class ContextStore implements AutoCloseable, RustHandle {
  private final IshClient client;
  private final io.github.ishharness.ContextStore facade;
  private final String storageDirectory;

  public ContextStore(IshClient client) {
    this(client, (String) null);
  }

  ContextStore(IshClient client, String storageDirectory) {
    this.client = client;
    this.storageDirectory = storageDirectory == null ? null : J.translate(
        () -> client.ops().contextStorageCreate(J.req(ContextStorageCreateRequest.class, "storage_dir", storageDirectory)).path());
    facade = J.translate(() -> new io.github.ishharness.ContextStore(client.ops()));
  }

  ContextStore(IshClient client, PersistenceStore persistence, String namespace) {
    this.client = client;
    storageDirectory = null;
    facade = J.translate(() -> new io.github.ishharness.ContextStore(client.ops(), J.req(ContextCreateRequest.class, "namespace", namespace), persistence.facade));
  }

  @Override
  public String handle() {
    return facade.handle();
  }

  void set(String key, Object value) {
    setWithRevision(key, value, null, null, null, null);
  }

  long setWithRevision(String key, Object value, String author, String description, Double timestamp, Long expectedRevision) {
    return J.translate(() -> facade.set(J.req(ContextSetRequest.class, "key", key, "value", value, "author", author,
        "description", description, "timestamp", timestamp, "expected_rev", expectedRevision)));
  }

  JsonNode get(String key) {
    return J.translate(() -> J.nodeOrNull(facade.get(J.req(ContextGetRequest.class, "key", key))));
  }

  boolean has(String key) {
    return J.translate(() -> facade.has(J.req(ContextHasRequest.class, "key", key)));
  }

  boolean delete(String key) {
    return J.translate(() -> facade.delete(J.req(ContextDeleteRequest.class, "key", key)).deleted());
  }

  String searchDocument(String key, String query) {
    return searchDocument(key, query, null);
  }

  String searchDocument(String key, String query, Integer limit) {
    return J.translate(() -> facade.searchDocument(J.req(ContextDocumentSearchRequest.class, "key", key, "query", query, "limit", limit)));
  }

  String compareDocument(String key, List<? extends Map<String, String>> queries) {
    return compareDocument(key, queries, null);
  }

  String compareDocument(String key, List<? extends Map<String, String>> queries, Integer limitEach) {
    return J.translate(() -> facade.compareDocument(J.req(ContextDocumentCompareRequest.class, "key", key, "queries", queries, "limit_each", limitEach)));
  }

  String readDocument(String key) {
    return readDocument(key, null, null, null, null);
  }

  String readDocument(String key, Integer startLine) {
    return readDocument(key, startLine, null, null, null);
  }

  String readDocument(String key, Integer startLine, Integer endLine, String path, Boolean full) {
    return J.translate(() -> facade.readDocument(J.req(ContextDocumentReadRequest.class, "key", key, "start_line", startLine, "end_line", endLine, "path", path, "full", full)));
  }

  JsonNode readLines(String key, Integer startLine, Integer endLine) {
    return J.translate(() -> J.nodeOrNull(facade.readLines(J.req(ContextReadLinesRequest.class, "key", key, "start_line", startLine, "end_line", endLine))));
  }

  JsonNode readBytes(String key, Integer offset, Integer limit) {
    return J.translate(() -> J.nodeOrNull(facade.readBytes(J.req(ContextReadBytesRequest.class, "key", key, "offset", offset, "limit", limit))));
  }

  String readFormattedSlice(String key, Integer startLine, Integer endLine) {
    return J.translate(() -> facade.readFormattedSlice(J.req(ContextReadFormattedRequest.class, "key", key, "start_line", startLine, "end_line", endLine)));
  }

  String searchFormatted(String key, String query, Boolean useRegex, Integer maxMatches) {
    return J.translate(() -> facade.searchFormatted(J.req(ContextSearchFormattedRequest.class, "key", key, "query", query, "use_regex", useRegex, "max_matches", maxMatches)));
  }

  String listFormatted() {
    return J.translate(() -> facade.listFormatted());
  }

  List<JsonNode> grep(String key, String pattern) {
    return grep(key, pattern, null, null);
  }

  List<JsonNode> grep(String key, String pattern, Integer contextLines, Integer maxMatches) {
    return J.translate(() -> facade.grep(J.req(ContextGrepRequest.class, "key", key, "pattern", pattern, "context_lines", contextLines, "max_matches", maxMatches))
        .stream().map(J::node).toList());
  }

  long append(String key, String content, String author, Long expectedRevision) {
    return J.translate(() -> facade.append(J.req(ContextAppendRequest.class, "key", key, "content", content, "author", author, "expected_rev", expectedRevision)));
  }

  long replaceLines(String key, int startLine, int endLine, String replacement) {
    return replaceLines(key, startLine, endLine, replacement, null, null);
  }

  long replaceLines(String key, int startLine, int endLine, String replacement, String author, Long expectedRevision) {
    return J.translate(() -> facade.replaceLines(J.req(ContextReplaceLinesRequest.class, "key", key, "start_line", startLine, "end_line", endLine,
        "replacement", replacement, "author", author, "expected_rev", expectedRevision)));
  }

  String listSections(String key) {
    return J.translate(() -> facade.listSections(J.req(ContextSectionsRequest.class, "key", key)));
  }

  String section(String key) {
    return section(key, null, null, null);
  }

  String section(String key, String heading, Integer maxDepth, Integer index) {
    return J.translate(() -> facade.section(J.req(ContextSectionRequest.class, "key", key, "heading", heading, "max_depth", maxDepth, "index", index)));
  }

  String project(String key, String path) {
    return J.translate(() -> facade.project(J.req(ContextProjectRequest.class, "key", key, "path", path)));
  }

  long patch(String key, String path, Object content) {
    return patch(key, path, content, null, null);
  }

  long patch(String key, String path, Object content, String author, Long expectedRevision) {
    return J.translate(() -> facade.patch(J.req(ContextPatchRequest.class, "key", key, "path", path, "content", content, "author", author, "expected_rev", expectedRevision)));
  }

  List<JsonNode> agentTools(String agentName, String defaultKey) {
    return EventBus.list(J.translate(() -> J.node(client.ops().contextAgentTools(J.req(ContextAgentToolsRequest.class,
        "handle", facade.handle(), "agent_name", agentName, "default_key", defaultKey, "storage_dir", storageDirectory)))).path("tools"));
  }

  String writeFile(String filename, String content) {
    return J.translate(() -> client.ops().contextFileWrite(J.req(ContextFileWriteRequest.class, "storage_dir", storageDirectory, "filename", filename, "content", content)).path());
  }

  String readFile(String filename) {
    return J.translate(() -> client.ops().contextFileRead(J.req(ContextFileReadRequest.class, "storage_dir", storageDirectory, "filename", filename)).content());
  }

  @Override
  public void close() {
    facade.close();
  }
}
