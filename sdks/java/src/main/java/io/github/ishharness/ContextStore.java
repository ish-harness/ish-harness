package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Rust-owned context store with progressive document retrieval. */
public final class ContextStore implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String handle;
  private final String storageDirectory;
  private boolean closed;

  public ContextStore(IshClient client) {
    this(client, null);
  }

  public ContextStore(IshClient client, String storageDirectory) {
    this.client = Objects.requireNonNull(client, "client");
    this.storageDirectory =
        storageDirectory == null
            ? null
            : invoke("context.storage.create", Map.of("storage_dir", storageDirectory))
                .path("path")
                .asText();
    this.handle = invoke("context.create", Map.of()).path("handle").asText();
    if (handle.isBlank()) throw new IshClient.IshException("Rust did not return a context handle");
  }

  String nativeHandle() { return handle; }
  String storageDirectory() { return storageDirectory; }

  /** Creates a context store whose JSON entries persist in the supplied store. */
  public ContextStore(IshClient client, PersistenceStore persistence, String namespace) {
    this(client, persistence, namespace, null);
  }

  /** Creates a durable context store and optionally configures its rooted file directory. */
  public ContextStore(
      IshClient client, PersistenceStore persistence, String namespace, String storageDirectory) {
    this.client = Objects.requireNonNull(client, "client");
    Objects.requireNonNull(persistence, "persistence");
    this.storageDirectory =
        storageDirectory == null
            ? null
            : invoke("context.storage.create", Map.of("storage_dir", storageDirectory))
                .path("path")
                .asText();
    Map<String, Object> request = new LinkedHashMap<>();
    request.put("persistence_handle", persistence.handle());
    request.put("namespace", namespace);
    this.handle = invoke("context.create", request).path("handle").asText();
    if (handle.isBlank()) throw new IshClient.IshException("Rust did not return a context handle");
  }

  public void set(String key, Object value) {
    setWithRevision(key, value, null, null, null, null);
  }

  public void set(String key, Object value, String author, String description, Double timestamp) {
    setWithRevision(key, value, author, description, timestamp, null);
  }

  public long setWithRevision(
      String key,
      Object value,
      String author,
      String description,
      Double timestamp,
      Long expectedRevision) {
    JsonNode portableValue = JSON.valueToTree(value);
    var payload = JSON.createObjectNode()
        .put("handle", handle)
        .put("key", key);
    payload.set("value", portableValue);
    if (author != null) payload.put("author", author);
    if (description != null) payload.put("description", description);
    if (timestamp != null) payload.put("timestamp", timestamp);
    if (expectedRevision != null) payload.put("expected_rev", expectedRevision);
    long revision = client.invoke("context.set", payload).path("revision").asLong();
    return revision;
  }

  public JsonNode get(String key) {
    JsonNode entry = invoke("context.get", Map.of("handle", handle, "key", key)).get("entry");
    return entry == null || entry.isNull() ? null : entry;
  }

  public boolean has(String key) {
    return invoke("context.has", Map.of("handle", handle, "key", key)).path("exists").asBoolean();
  }

  public boolean delete(String key, Long expectedRevision) {
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("key", key);
    if (expectedRevision != null) payload.put("expected_rev", expectedRevision);
    return invoke("context.delete", payload).path("deleted").asBoolean();
  }

  public boolean delete(String key) {
    return delete(key, null);
  }

  public List<JsonNode> list() {
    List<JsonNode> entries = new ArrayList<>();
    invoke("context.list", Map.of("handle", handle)).path("entries").forEach(entries::add);
    return List.copyOf(entries);
  }

  public String prompt() {
    return invoke("context.prompt", Map.of("handle", handle)).path("prompt").asText();
  }

  IshClient client() {
    return client;
  }

  public String inspectDocument(String key) {
    return documentCall("context.document.inspect", Map.of("key", key));
  }

  public String searchDocument(String key, String query, int limit) {
    return documentCall(
        "context.document.search", Map.of("key", key, "query", query, "limit", limit));
  }

  public String searchDocument(String key, String query) {
    return documentCall("context.document.search", Map.of("key", key, "query", query));
  }

  public String compareDocument(String key, List<Map<String, String>> queries, int limitEach) {
    return documentCall(
        "context.document.compare",
        Map.of("key", key, "queries", queries, "limit_each", limitEach));
  }

  public String compareDocument(String key, List<Map<String, String>> queries) {
    return documentCall("context.document.compare", Map.of("key", key, "queries", queries));
  }

  public String readDocument(
      String key, int startLine, Integer endLine, String path, boolean full) {
    return readDocumentRequest(key, startLine, endLine, path, full);
  }

  private String readDocumentRequest(
      String key, int startLine, Integer endLine, String path, Boolean full) {
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("key", key);
    payload.put("start_line", startLine);
    if (endLine != null) payload.put("end_line", endLine);
    if (path != null) payload.put("path", path);
    if (full != null) payload.put("full", full);
    return documentCall("context.document.read", payload);
  }

  public String readDocument(String key) {
    return documentCall("context.document.read", Map.of("key", key));
  }

  public String readDocument(String key, int startLine) {
    return readDocumentRequest(key, startLine, null, null, null);
  }

  public String readDocument(String key, int startLine, Integer endLine) {
    return readDocumentRequest(key, startLine, endLine, null, null);
  }

  public String readDocument(String key, int startLine, Integer endLine, String path) {
    return readDocumentRequest(key, startLine, endLine, path, null);
  }

  public JsonNode documentStats(String key) {
    return invoke("context.document.stats", Map.of("handle", handle, "key", key));
  }

  public JsonNode readLines(String key) {
    return readLines(key, null, null);
  }

  public JsonNode readLines(String key, Integer startLine) {
    return readLines(key, startLine, null);
  }

  public JsonNode readLines(String key, Integer startLine, Integer endLine) {
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("key", key);
    if (startLine != null) payload.put("start_line", startLine);
    if (endLine != null) payload.put("end_line", endLine);
    JsonNode value = invoke("context.read_lines", payload).get("slice");
    return value == null || value.isNull() ? null : value.deepCopy();
  }

  public JsonNode readBytes(String key) {
    return readBytes(key, null, null);
  }

  public JsonNode readBytes(String key, Integer offset) {
    return readBytes(key, offset, null);
  }

  public JsonNode readBytes(String key, Integer offset, Integer limit) {
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("key", key);
    if (offset != null) payload.put("offset", offset);
    if (limit != null) payload.put("limit", limit);
    JsonNode value = invoke("context.read_bytes", payload).get("slice");
    return value == null || value.isNull() ? null : value.deepCopy();
  }

  public String readFormattedSlice(String key, int startLine, Integer endLine) {
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("key", key);
    payload.put("start_line", startLine);
    if (endLine != null) payload.put("end_line", endLine);
    return invoke("context.read_formatted", payload).path("output").asText();
  }

  public String readFormattedSlice(String key) {
    return invoke("context.read_formatted", Map.of("handle", handle, "key", key)).path("output").asText();
  }

  public String searchFormatted(String key, String query, boolean useRegex, int maxMatches) {
    return invoke(
            "context.search_formatted",
            Map.of(
                "handle",
                handle,
                "key",
                key,
                "query",
                query,
                "use_regex",
                useRegex,
                "max_matches",
                maxMatches))
        .path("output")
        .asText();
  }

  public String searchFormatted(String key, String query) {
    return invoke("context.search_formatted", Map.of("handle", handle, "key", key, "query", query)).path("output").asText();
  }

  public String listFormatted() {
    return invoke("context.list_formatted", Map.of("handle", handle)).path("output").asText();
  }

  public List<JsonNode> agentTools(String agentName, String defaultKey) {
    return agentTools(agentName, defaultKey, false);
  }

  List<JsonNode> agentTools(String agentName, String defaultKey, boolean blackboardOnly) {
    Map<String, Object> request = new LinkedHashMap<>();
    request.put("handle", handle);
    request.put("agent_name", agentName);
    if (defaultKey != null) request.put("default_key", defaultKey);
    if (blackboardOnly) request.put("blackboard_only", true);
    if (storageDirectory != null) request.put("storage_dir", storageDirectory);
    List<JsonNode> tools = new ArrayList<>();
    invoke("context.agent_tools", request)
        .path("tools")
        .forEach(tool -> tools.add(tool.deepCopy()));
    return List.copyOf(tools);
  }

  public List<JsonNode> agentTools(String agentName) {
    return agentTools(agentName, null);
  }

  public List<JsonNode> agentTools() {
    return agentTools(null, null);
  }

  public String checkStoragePath(String filename) {
    Map<String, Object> request = new LinkedHashMap<>();
    request.put("storage_dir", storageDirectory);
    request.put("filename", filename);
    return invoke("context.check_storage_path", request)
        .path("path")
        .asText();
  }

  public String writeFile(String filename, String content) {
    Map<String, Object> request = new LinkedHashMap<>();
    request.put("storage_dir", storageDirectory);
    request.put("filename", filename);
    request.put("content", content);
    return invoke("context.file.write", request)
        .path("path")
        .asText();
  }

  public String readFile(String filename) {
    Map<String, Object> request = new LinkedHashMap<>();
    request.put("storage_dir", storageDirectory);
    request.put("filename", filename);
    return invoke("context.file.read", request)
        .path("content")
        .asText();
  }

  public List<JsonNode> grep(String key, String pattern, int contextLines, int maxMatches) {
    List<JsonNode> matches = new ArrayList<>();
    invoke(
            "context.grep",
            Map.of(
                "handle",
                handle,
                "key",
                key,
                "pattern",
                pattern,
                "context_lines",
                contextLines,
                "max_matches",
                maxMatches))
        .path("matches")
        .forEach(item -> matches.add(item.deepCopy()));
    return List.copyOf(matches);
  }

  public List<JsonNode> grep(String key, String pattern, int contextLines) {
    List<JsonNode> matches = new ArrayList<>();
    invoke("context.grep", Map.of("handle", handle, "key", key, "pattern", pattern,
        "context_lines", contextLines)).path("matches").forEach(item -> matches.add(item.deepCopy()));
    return List.copyOf(matches);
  }

  public List<JsonNode> grep(String key, String pattern) {
    List<JsonNode> matches = new ArrayList<>();
    invoke("context.grep", Map.of("handle", handle, "key", key, "pattern", pattern))
        .path("matches").forEach(item -> matches.add(item.deepCopy()));
    return List.copyOf(matches);
  }

  public long append(String key, String content, String author, Long expectedRevision) {
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("key", key);
    payload.put("content", content);
    if (author != null) payload.put("author", author);
    if (expectedRevision != null) payload.put("expected_rev", expectedRevision);
    return invoke("context.append", payload).path("revision").asLong();
  }

  public long append(String key, String content) {
    return invoke("context.append", Map.of("handle", handle, "key", key, "content", content))
        .path("revision").asLong();
  }

  public long replaceLines(
      String key,
      int startLine,
      int endLine,
      String replacement,
      String author,
      Long expectedRevision) {
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("key", key);
    payload.put("start_line", startLine);
    payload.put("end_line", endLine);
    payload.put("replacement", replacement);
    if (author != null) payload.put("author", author);
    if (expectedRevision != null) payload.put("expected_rev", expectedRevision);
    return invoke("context.replace_lines", payload).path("revision").asLong();
  }

  public long replaceLines(
      String key, int startLine, int endLine, String replacement, String author) {
    return replaceLines(key, startLine, endLine, replacement, author, null);
  }

  public long replaceLines(String key, int startLine, int endLine, String replacement) {
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle); payload.put("key", key); payload.put("start_line", startLine);
    payload.put("end_line", endLine); payload.put("replacement", replacement);
    return invoke("context.replace_lines", payload).path("revision").asLong();
  }

  public String listSections(String key) {
    return documentCall("context.sections", Map.of("key", key));
  }

  public String section(String key, String heading, Integer maxDepth, Integer index) {
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("key", key);
    payload.put("heading", heading);
    if (maxDepth != null) payload.put("max_depth", maxDepth);
    if (index != null) payload.put("index", index);
    return documentCall("context.section", payload);
  }

  public String section(String key, String heading) {
    return section(key, heading, null, null);
  }

  public String section(String key) {
    return documentCall("context.section", Map.of("key", key));
  }

  public String project(String key, String path) {
    return documentCall("context.project", Map.of("key", key, "path", path));
  }

  public long patch(String key, String path, Object content, String author, Long expectedRevision) {
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("key", key);
    payload.put("path", path);
    payload.put("content", content);
    if (author != null) payload.put("author", author);
    if (expectedRevision != null) payload.put("expected_rev", expectedRevision);
    return invoke("context.patch", payload).path("revision").asLong();
  }

  public long patch(String key, String path, Object content, String author) {
    return patch(key, path, content, author, null);
  }

  public long patch(String key, String path, Object content) {
    return invoke("context.patch", Map.of("handle", handle, "key", key, "path", path, "content", content))
        .path("revision").asLong();
  }

  public void clear() {
    invoke("context.clear", Map.of("handle", handle));
  }

  private String documentCall(String operation, Map<String, ?> params) {
    Map<String, Object> payload = new LinkedHashMap<>(params);
    payload.put("handle", handle);
    return invoke(operation, payload).path("output").asText();
  }

  private JsonNode invoke(String operation, Map<String, ?> payload) {
    return client.invoke(operation, JSON.valueToTree(payload));
  }

  @Override
  public void close() {
    if (closed) return;
    invoke("handle.close", Map.of("handle", handle));
    closed = true;
  }



}
