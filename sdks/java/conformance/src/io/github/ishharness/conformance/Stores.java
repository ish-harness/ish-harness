// Stores.java is TEST-HARNESS GLUE, not SDK code. Positional adapters over the generated MemoryStore and SkillCatalog
// facades and the generated typed handles (DataObjectHandle, DataBlobHandle, ScratchpadHandle, PlanHandle, AgentsMdHandle,
// Bm25Handle), with the shapes the upstream runner calls. Each member builds the generated request record (J.req) and returns
// the response reshaped to what the runner reads; none of them decides anything.
package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import io.github.ishharness.*;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;

final class MemoryStore implements AutoCloseable {
  record Entry(String scope, String key, String content) {}

  record SearchResult(List<Entry> entries, String promptBlock) {}

  private final IshClient client;
  private final io.github.ishharness.MemoryStore facade;

  MemoryStore(IshClient client) {
    this(client, (String) null);
  }

  MemoryStore(IshClient client, String defaultScope) {
    this.client = client;
    facade = J.translate(() -> new io.github.ishharness.MemoryStore(client.ops(), J.req(MemoryCreateRequest.class, "default_scope", defaultScope), (io.github.ishharness.PersistenceStore) null));
  }

  MemoryStore(IshClient client, PersistenceStore persistence, String namespace, String defaultScope) {
    this.client = client;
    facade = J.translate(() -> new io.github.ishharness.MemoryStore(client.ops(),
        J.req(MemoryCreateRequest.class, "namespace", namespace, "default_scope", defaultScope), persistence.facade));
  }

  void store(String key, String content) {
    store(key, content, null);
  }

  void store(String key, String content, String scope) {
    J.translate(() -> { facade.store(J.req(MemoryStoreRequest.class, "key", key, "content", content, "scope", scope)); return null; });
  }

  String get(String key) {
    return get(key, null);
  }

  String get(String key, String scope) {
    return J.translate(() -> facade.get(J.req(MemoryGetRequest.class, "key", key, "scope", scope)));
  }

  SearchResult search(String query) {
    return search(query, null);
  }

  SearchResult search(String query, String scope) {
    JsonNode value = J.translate(() -> J.node(facade.search(J.req(MemorySearchRequest.class, "query", query, "scope", scope))));
    List<Entry> entries = new ArrayList<>();
    value.path("results").forEach(item -> entries.add(new Entry(item.path("scope").asText(), item.path("key").asText(), item.path("content").asText())));
    return new SearchResult(entries, value.path("prompt_block").asText());
  }

  String recallFormatted(String query, String scope) {
    return J.translate(() -> facade.recallFormatted(J.req(MemoryRecallRequest.class, "query", query, "scope", scope)));
  }

  String systemPromptBlock() {
    return J.translate(() -> facade.getSystemPromptBlock());
  }

  void attachTools(IshClient.AgentRequest request) {
    JsonNode tools = J.translate(() -> J.node(client.ops().memoryAgentTools(J.req(MemoryAgentToolsRequest.class, "handle", facade.handle())))).path("tools");
    tools.forEach(tool -> request.operationTool((com.fasterxml.jackson.databind.node.ObjectNode) tool.deepCopy()));
  }

  void clear() {
    J.translate(() -> { facade.clear(); return null; });
  }

  @Override
  public void close() {
    facade.close();
  }
}

final class SkillCatalog implements AutoCloseable {
  record LoadResult(List<String> loaded, List<JsonNode> diagnostics) {}

  record Activation(String name, String description, String content, List<String> activeSkills, List<String> evicted) {}

  private static List<String> strings(JsonNode array) {
    List<String> out = new ArrayList<>();
    array.forEach(item -> out.add(item.asText()));
    return out;
  }

  private final IshClient client;
  private final io.github.ishharness.SkillCatalog facade;

  SkillCatalog(IshClient client) {
    this.client = client;
    facade = J.translate(() -> new io.github.ishharness.SkillCatalog(client.ops()));
  }

  void register(String name, String description, String content) {
    J.translate(() -> { facade.register(J.req(SkillsRegisterRequest.class, "name", name, "description", description, "content", content)); return null; });
  }

  LoadResult addSearchPath(String path) {
    JsonNode value = J.translate(() -> J.node(facade.addSearchPath(J.req(SkillsAddSearchPathRequest.class, "path", path))));
    return new LoadResult(strings(value.path("loaded")), EventBus.list(value.path("diagnostics")));
  }

  boolean remove(String name) {
    return J.translate(() -> facade.remove(J.req(SkillsRemoveRequest.class, "name", name)));
  }

  String get(String name) {
    return J.translate(() -> facade.get(J.req(SkillsGetRequest.class, "name", name)));
  }

  List<String> search(String query) {
    return search(query, null);
  }

  List<String> search(String query, Integer limit) {
    return J.translate(() -> facade.search(J.req(SkillsSearchRequest.class, "query", query, "limit", limit)));
  }

  String catalogPrompt() {
    return catalogPrompt(null, null);
  }

  String catalogPrompt(Integer maxItems) {
    return catalogPrompt(maxItems, null);
  }

  /** A format outside the schema enum goes through the untyped call so that Rust, not the glue, rejects it. */
  String catalogPrompt(Integer maxItems, String format) {
    Map<String, Object> request = new java.util.LinkedHashMap<>();
    request.put("handle", facade.handle());
    if (maxItems != null) request.put("max_items", maxItems);
    if (format != null) request.put("catalog_format", format);
    return J.translate(() -> J.node(client.ops().invoke("skills.prompt", J.node(request)))).path("prompt").asText();
  }

  Activation activateCurrent(String name, Integer maxActive) {
    JsonNode value = J.translate(() -> J.node(facade.activate(J.req(SkillsActivateRequest.class, "name", name, "max_active", maxActive))));
    return new Activation(value.path("name").asText(), value.path("description").asText(), value.path("content").asText(),
        strings(value.path("active_skills")), strings(value.path("evicted")));
  }

  List<String> activeSkills() {
    return strings(J.translate(() -> J.node(facade.activeSkills())));
  }

  List<String> listFiles(String skillDirectory, String subdirectory) {
    return J.translate(() -> facade.listFiles(J.req(SkillsListFilesRequest.class, "skill_dir", skillDirectory, "subdir", subdirectory)));
  }

  String readReference(String skillDirectory, String skillName, String relativePath) {
    return J.translate(() -> facade.readReference(J.req(SkillsReadReferenceRequest.class, "skill_dir", skillDirectory, "skill_name", skillName, "relative_path", relativePath)));
  }

  JsonNode parseMarkdown(String content) {
    return J.translate(() -> J.node(facade.parseMarkdown(J.req(SkillsParseMarkdownRequest.class, "content", content))));
  }

  void attachTools(IshClient.AgentRequest request, Integer maxActive) {
    request.skillCatalogHandle(facade.handle());
    if (maxActive != null) request.maxActiveSkills(maxActive);
  }

  IshClient.AgentToolOptions bindTool(IshClient.AgentToolOptions options, String skillName) {
    return options.requiresSkill(skillName).skillCatalogHandle(facade.handle());
  }

  @Override
  public void close() {
    facade.close();
  }
}

final class DataTables {
  private DataTables() {}

  static byte[] bytes(JsonNode array) {
    if (array == null || !array.isArray()) return null;
    byte[] out = new byte[array.size()];
    for (int i = 0; i < out.length; i++) out[i] = (byte) array.get(i).asInt();
    return out;
  }

  static List<Integer> unsigned(byte[] value) {
    List<Integer> out = new ArrayList<>();
    for (byte item : value) out.add(item & 0xff);
    return out;
  }

  static final class ObjectTable implements AutoCloseable {
    private final DataObjectHandle handle;

    ObjectTable(IshClient client) {
      handle = J.translate(() -> client.ops().dataObjectCreateHandle());
    }

    String handle() {
      return handle.id();
    }

    String getHandle() {
      return handle.id();
    }

    int size() {
      return J.translate(() -> J.node(handle.len())).path("count").asInt();
    }

    String store(String text) {
      return J.translate(() -> J.node(handle.store(J.req(DataObjectStoreRequest.class, "text", text)))).path("reference").asText();
    }

    String store(byte[] value) {
      return J.translate(() -> J.node(handle.store(J.req(DataObjectStoreRequest.class, "bytes", unsigned(value))))).path("reference").asText();
    }

    byte[] get(String reference) {
      return bytes(J.translate(() -> J.node(handle.get(J.req(DataObjectGetRequest.class, "reference", reference)))).path("bytes"));
    }

    String getString(String reference) {
      JsonNode text = J.translate(() -> J.node(handle.getStr(J.req(DataObjectGetStrRequest.class, "reference", reference)))).path("text");
      return text.isTextual() ? text.asText() : null;
    }

    boolean contains(String reference) {
      return J.translate(() -> J.node(handle.contains(J.req(DataObjectContainsRequest.class, "reference", reference)))).path("contains").asBoolean();
    }

    boolean delete(String reference) {
      return J.translate(() -> J.node(handle.delete(J.req(DataObjectDeleteRequest.class, "reference", reference)))).path("deleted").asBoolean();
    }

    void clear() {
      J.translate(() -> { handle.clear(); return null; });
    }

    @Override
    public void close() {
      handle.close();
    }
  }

  static final class BlobTable implements AutoCloseable {
    record Blob(String reference, JsonNode metadata) {}

    private final DataBlobHandle handle;

    BlobTable(IshClient client) {
      this(client, null, null);
    }

    BlobTable(IshClient client, String directory) {
      this(client, directory, null);
    }

    BlobTable(IshClient client, String directory, Long cacheCapacityBytes) {
      handle = J.translate(() -> client.ops().dataBlobCreateHandle(J.req(DataBlobCreateRequest.class, "directory", directory, "cache_capacity_bytes", cacheCapacityBytes)));
    }

    String handle() {
      return handle.id();
    }

    String getHandle() {
      return handle.id();
    }

    Blob store(String text) {
      return store(text, null, null);
    }

    Blob store(String text, String mimeType, String filename) {
      return stored(J.translate(() -> J.node(handle.store(J.req(DataBlobStoreRequest.class, "text", text, "mime_type", mimeType, "filename", filename)))));
    }

    Blob store(byte[] value, String mimeType, String filename) {
      return stored(J.translate(() -> J.node(handle.store(J.req(DataBlobStoreRequest.class, "bytes", unsigned(value), "mime_type", mimeType, "filename", filename)))));
    }

    private static Blob stored(JsonNode value) {
      return new Blob(value.path("reference").asText(), value.path("metadata"));
    }

    byte[] get(String reference) {
      return bytes(J.translate(() -> J.node(handle.get(J.req(DataBlobGetRequest.class, "reference", reference)))).path("bytes"));
    }

    JsonNode metadata(String reference) {
      return J.translate(() -> J.node(handle.metadata(J.req(DataBlobMetadataRequest.class, "reference", reference)))).path("metadata");
    }

    boolean contains(String reference) {
      return J.translate(() -> J.node(handle.contains(J.req(DataBlobContainsRequest.class, "reference", reference)))).path("contains").asBoolean();
    }

    String getPath(String reference) {
      return J.translate(() -> J.node(handle.path(J.req(DataBlobPathRequest.class, "reference", reference)))).path("path").asText();
    }

    JsonNode cacheStats() {
      return J.translate(() -> J.node(handle.cacheStats()));
    }

    void clear() {
      J.translate(() -> { handle.clear(); return null; });
    }

    @Override
    public void close() {
      handle.close();
    }
  }
}

final class LwwScratchpad implements AutoCloseable {
  private final ScratchpadHandle handle;

  LwwScratchpad(IshClient client, String nodeId) {
    handle = J.translate(() -> client.ops().scratchpadCreateHandle(J.req(ScratchpadCreateRequest.class, "node_id", nodeId)));
  }

  void set(String key, Object value, double timestamp) {
    J.translate(() -> { handle.set(J.req(ScratchpadSetRequest.class, "key", key, "value", value, "timestamp", timestamp)); return null; });
  }

  JsonNode get(String key) {
    JsonNode value = J.translate(() -> J.node(handle.get(J.req(ScratchpadGetRequest.class, "key", key)))).path("value");
    return value.isMissingNode() || value.isNull() ? null : value;
  }

  JsonNode export() {
    return J.translate(() -> J.node(handle.export()));
  }

  int merge(Map<String, ?> entries) {
    return J.translate(() -> J.node(handle.merge(J.req(ScratchpadMergeRequest.class, "entries", entries)))).path("merged").asInt();
  }

  @Override
  public void close() {
    handle.close();
  }
}

final class Plan implements AutoCloseable {
  private final PlanHandle handle;

  Plan(IshClient client) {
    handle = J.translate(() -> client.ops().planCreateHandle());
  }

  String update(List<JsonNode> steps) {
    return J.translate(() -> J.node(handle.update(J.req(PlanUpdateRequest.class, "steps", steps)))).path("markdown").asText();
  }

  JsonNode steps() {
    return J.translate(() -> J.node(handle.steps())).path("steps");
  }

  String toMarkdown() {
    return J.translate(() -> J.node(handle.markdown())).path("markdown").asText();
  }

  List<JsonNode> agentTools() {
    return EventBus.list(J.translate(() -> J.node(handle.agentTools())).path("tools"));
  }

  @Override
  public void close() {
    handle.close();
  }
}

final class AgentsMdMemory implements AutoCloseable {
  private final AgentsMdHandle handle;

  AgentsMdMemory(IshClient client, String path) {
    handle = J.translate(() -> client.ops().agentsMdCreateHandle(J.req(AgentsMdCreateRequest.class, "path", path)));
  }

  String load() {
    return J.translate(() -> J.node(handle.load())).path("content").asText();
  }

  void append(String content) {
    J.translate(() -> { handle.append(J.req(AgentsMdAppendRequest.class, "content", content)); return null; });
  }

  void appendPitfall(String pitfall, String context) {
    J.translate(() -> { handle.appendPitfall(J.req(AgentsMdAppendPitfallRequest.class, "pitfall", pitfall, "context", context)); return null; });
  }

  @Override
  public void close() {
    handle.close();
  }
}

final class BM25Index implements AutoCloseable {
  record Hit(int documentId, double score, JsonNode metadata) {}

  private final Bm25Handle handle;

  BM25Index(IshClient client, Double k1, Double b) {
    handle = J.translate(() -> client.ops().bm25CreateHandle(J.req(Bm25CreateRequest.class, "k1", k1, "b", b)));
  }

  int documentCount() {
    return J.translate(() -> J.node(handle.numDocs())).path("num_docs").asInt();
  }

  List<String> tokenize(String text) {
    List<String> tokens = new ArrayList<>();
    J.translate(() -> J.node(handle.tokenize(J.req(Bm25TokenizeRequest.class, "text", text)))).path("tokens").forEach(token -> tokens.add(token.asText()));
    return tokens;
  }

  int addDocument(String text) {
    return addDocument(text, null);
  }

  int addDocument(String text, Object metadata) {
    return J.translate(() -> J.node(handle.add(J.req(Bm25AddRequest.class, "text", text, "metadata", metadata)))).path("doc_id").asInt();
  }

  List<Hit> search(String query) {
    return search(query, null);
  }

  List<Hit> search(String query, Integer topK) {
    List<Hit> hits = new ArrayList<>();
    J.translate(() -> J.node(handle.search(J.req(Bm25SearchRequest.class, "query", query, "top_k", topK)))).path("results").forEach(hit -> hits.add(
        new Hit(hit.path("doc_id").asInt(), hit.path("score").asDouble(), hit.hasNonNull("metadata") ? hit.path("metadata") : null)));
    return hits;
  }

  @Override
  public void close() {
    handle.close();
  }
}
