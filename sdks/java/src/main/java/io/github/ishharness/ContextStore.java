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
  private final Map<String, HostEntry> hostEntries = new LinkedHashMap<>();
  private boolean closed;

  private record HostEntry(Object value, String author, String description, double timestamp) {}
  record HostValueLookup(boolean found, Object value) {}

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
    setWithRevision(key, value, "system", "", null, null);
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
    ensureOpen();
    JsonNode portableValue;
    try {
      portableValue = JSON.valueToTree(value);
    } catch (IllegalArgumentException error) {
      if (expectedRevision != null) throw error;
      return setHostValue(key, value, author, description);
    }
    var payload = JSON.createObjectNode()
        .put("handle", handle)
        .put("key", key)
        .put("author", author)
        .put("description", description);
    payload.set("value", portableValue);
    if (timestamp != null) payload.put("timestamp", timestamp);
    if (expectedRevision != null) payload.put("expected_rev", expectedRevision);
    long revision = client.invoke("context.set", payload).path("revision").asLong();
    hostEntries.remove(key);
    return revision;
  }

  /** Stores an arbitrary host-language value without serializing it through Rust. */
  public long setHostValue(String key, Object value, String author, String description) {
    ensureOpen();
    invoke("context.delete", Map.of("handle", handle, "key", key));
    hostEntries.put(
        key,
        new HostEntry(
            value,
            author == null ? "system" : author,
            description == null ? "" : description,
            System.currentTimeMillis() / 1000.0));
    return 1;
  }

  public long setHostValue(String key, Object value) {
    return setHostValue(key, value, "system", "");
  }

  /** Reads a host value, or a Rust-backed JSON value when the key is portable. */
  public Object getHostValue(String key) {
    ensureOpen();
    HostEntry hostEntry = hostEntries.get(key);
    if (hostEntry != null) return hostEntry.value();
    JsonNode entry = get(key);
    return entry == null ? null : entry.get("value");
  }

  HostValueLookup findHostValue(String key) {
    HostEntry entry = hostEntries.get(key);
    return entry == null ? new HostValueLookup(false, null) : new HostValueLookup(true, entry.value());
  }

  public JsonNode get(String key) {
    ensureOpen();
    JsonNode entry = invoke("context.get", Map.of("handle", handle, "key", key)).get("entry");
    return entry == null || entry.isNull() ? null : entry;
  }

  public boolean has(String key) {
    ensureOpen();
    if (hostEntries.containsKey(key)) return true;
    return invoke("context.has", Map.of("handle", handle, "key", key)).path("exists").asBoolean();
  }

  public boolean delete(String key, Long expectedRevision) {
    ensureOpen();
    if (hostEntries.remove(key) != null) return true;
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
    ensureOpen();
    List<JsonNode> entries = new ArrayList<>();
    invoke("context.list", Map.of("handle", handle)).path("entries").forEach(entries::add);
    Map<String, String> previews = new LinkedHashMap<>();
    formatHostEntries("").path("entries").forEach(entry -> previews.put(entry.path("key").asText(), entry.path("preview").asText()));
    hostEntries.forEach(
        (key, value) -> {
          var entry = JSON.createObjectNode();
          entry.put("key", key);
          entry.put("author", value.author());
          entry.put("description", value.description());
          entry.put("preview", previews.get(key));
          entry.put("timestamp", value.timestamp());
          entry.put("revision", 1);
          entries.add(entry);
        });
    return List.copyOf(entries);
  }

  public String prompt() {
    ensureOpen();
    String prompt = invoke("context.prompt", Map.of("handle", handle)).path("prompt").asText();
    if (hostEntries.isEmpty()) return prompt;
    return formatHostEntries(prompt).path("prompt").asText();
  }

  private JsonNode formatHostEntries(String prompt) {
    List<Map<String, Object>> entries = hostEntries.entrySet().stream()
        .map(entry -> Map.<String, Object>of("key", entry.getKey(), "text", String.valueOf(entry.getValue().value())))
        .toList();
    return invoke("context.format_host_entries", Map.of("prompt", prompt, "entries", entries));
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
    return searchDocument(key, query, 6);
  }

  public String compareDocument(String key, List<Map<String, String>> queries, int limitEach) {
    return documentCall(
        "context.document.compare",
        Map.of("key", key, "queries", queries, "limit_each", limitEach));
  }

  public String compareDocument(String key, List<Map<String, String>> queries) {
    return compareDocument(key, queries, 1);
  }

  public String readDocument(
      String key, int startLine, Integer endLine, String path, boolean full) {
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("key", key);
    payload.put("start_line", startLine);
    if (endLine != null) payload.put("end_line", endLine);
    if (path != null) payload.put("path", path);
    payload.put("full", full);
    return documentCall("context.document.read", payload);
  }

  public String readDocument(String key) {
    return readDocument(key, 1, null, null, false);
  }

  public String readDocument(String key, int startLine) {
    return readDocument(key, startLine, null, null, false);
  }

  public String readDocument(String key, int startLine, Integer endLine) {
    return readDocument(key, startLine, endLine, null, false);
  }

  public String readDocument(String key, int startLine, Integer endLine, String path) {
    return readDocument(key, startLine, endLine, path, false);
  }

  public JsonNode documentStats(String key) {
    ensureOpen();
    return invoke("context.document.stats", Map.of("handle", handle, "key", key));
  }

  public JsonNode readLines(String key) {
    return readLines(key, null, null);
  }

  public JsonNode readLines(String key, Integer startLine) {
    return readLines(key, startLine, null);
  }

  public JsonNode readLines(String key, Integer startLine, Integer endLine) {
    ensureOpen();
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
    ensureOpen();
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("key", key);
    if (offset != null) payload.put("offset", offset);
    if (limit != null) payload.put("limit", limit);
    JsonNode value = invoke("context.read_bytes", payload).get("slice");
    return value == null || value.isNull() ? null : value.deepCopy();
  }

  public String readFormattedSlice(String key, int startLine, Integer endLine) {
    ensureOpen();
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("key", key);
    payload.put("start_line", startLine);
    if (endLine != null) payload.put("end_line", endLine);
    return invoke("context.read_formatted", payload).path("output").asText();
  }

  public String readFormattedSlice(String key) {
    return readFormattedSlice(key, 1, null);
  }

  public String searchFormatted(String key, String query, boolean useRegex, int maxMatches) {
    ensureOpen();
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
    return searchFormatted(key, query, false, 10);
  }

  public String listFormatted() {
    ensureOpen();
    return invoke("context.list_formatted", Map.of("handle", handle)).path("output").asText();
  }

  public List<JsonNode> agentTools(String agentName, String defaultKey) {
    return agentTools(agentName, defaultKey, false);
  }

  List<JsonNode> agentTools(String agentName, String defaultKey, boolean blackboardOnly) {
    ensureOpen();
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
    return agentTools("agent", null);
  }

  public String checkStoragePath(String filename) {
    ensureOpen();
    return invoke(
            "context.check_storage_path",
            Map.of("storage_dir", requireStorageDirectory(), "filename", filename))
        .path("path")
        .asText();
  }

  public String writeFile(String filename, String content) {
    ensureOpen();
    return invoke(
            "context.file.write",
            Map.of(
                "storage_dir", requireStorageDirectory(), "filename", filename, "content", content))
        .path("path")
        .asText();
  }

  public String readFile(String filename) {
    ensureOpen();
    return invoke(
            "context.file.read",
            Map.of("storage_dir", requireStorageDirectory(), "filename", filename))
        .path("content")
        .asText();
  }

  public List<String> listFiles() {
    ensureOpen();
    List<String> files = new ArrayList<>();
    invoke("skills.list_files", Map.of("skill_dir", requireStorageDirectory(), "subdir", "."))
        .path("files")
        .forEach(item -> files.add(item.asText()));
    return List.copyOf(files);
  }

  public List<JsonNode> grep(String key, String pattern, int contextLines, int maxMatches) {
    ensureOpen();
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
    return grep(key, pattern, contextLines, 20);
  }

  public List<JsonNode> grep(String key, String pattern) {
    return grep(key, pattern, 2, 20);
  }

  public long append(String key, String content, String author, Long expectedRevision) {
    ensureOpen();
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("key", key);
    payload.put("content", content);
    payload.put("author", author);
    if (expectedRevision != null) payload.put("expected_rev", expectedRevision);
    return invoke("context.append", payload).path("revision").asLong();
  }

  public long append(String key, String content) {
    return append(key, content, "system", null);
  }

  public long replaceLines(
      String key,
      int startLine,
      int endLine,
      String replacement,
      String author,
      Long expectedRevision) {
    ensureOpen();
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("key", key);
    payload.put("start_line", startLine);
    payload.put("end_line", endLine);
    payload.put("replacement", replacement);
    payload.put("author", author);
    if (expectedRevision != null) payload.put("expected_rev", expectedRevision);
    return invoke("context.replace_lines", payload).path("revision").asLong();
  }

  public long replaceLines(
      String key, int startLine, int endLine, String replacement, String author) {
    return replaceLines(key, startLine, endLine, replacement, author, null);
  }

  public long replaceLines(String key, int startLine, int endLine, String replacement) {
    return replaceLines(key, startLine, endLine, replacement, "system", null);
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
    return section(key, "", null, null);
  }

  public String project(String key, String path) {
    return documentCall("context.project", Map.of("key", key, "path", path));
  }

  public long patch(String key, String path, Object content, String author, Long expectedRevision) {
    ensureOpen();
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("key", key);
    payload.put("path", path);
    payload.put("content", content);
    payload.put("author", author);
    if (expectedRevision != null) payload.put("expected_rev", expectedRevision);
    return invoke("context.patch", payload).path("revision").asLong();
  }

  public long patch(String key, String path, Object content, String author) {
    return patch(key, path, content, author, null);
  }

  public long patch(String key, String path, Object content) {
    return patch(key, path, content, "system", null);
  }

  public void clear() {
    ensureOpen();
    hostEntries.clear();
    invoke("context.clear", Map.of("handle", handle));
  }

  private static String hostPreview(Object value) {
    String preview = value == null ? "null" : value.toString();
    return preview.length() > 120 ? preview.substring(0, 120) + "..." : preview;
  }

  private String documentCall(String operation, Map<String, ?> params) {
    ensureOpen();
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
    hostEntries.clear();
    invoke("handle.close", Map.of("handle", handle));
    closed = true;
  }

  private void ensureOpen() {
    if (closed) throw new IllegalStateException("ContextStore is closed");
  }

  private String requireStorageDirectory() {
    if (storageDirectory == null || storageDirectory.isBlank())
      throw new IllegalStateException("ContextStore has no storage directory configured");
    return storageDirectory;
  }
}
