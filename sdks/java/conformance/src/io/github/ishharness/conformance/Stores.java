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
    facade = J.translate(() -> new io.github.ishharness.MemoryStore(client, J.req(MemoryCreateRequest.class, "default_scope", defaultScope), (io.github.ishharness.PersistenceStore) null));
  }

  MemoryStore(IshClient client, PersistenceStore persistence, String namespace, String defaultScope) {
    this.client = client;
    facade = J.translate(() -> new io.github.ishharness.MemoryStore(client,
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

  JsonNode tools() {
    return J.translate(() -> J.node(client.memoryAgentTools(J.req(MemoryAgentToolsRequest.class, "handle", facade.handle())))).path("tools");
  }

  void attachTools(IshClient.AgentRequest request) {
    request.addTools(IshClient.Tool.fromDescriptors(tools()));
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
    facade = J.translate(() -> new io.github.ishharness.SkillCatalog(client));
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
    return J.translate(() -> J.node(client.invoke("skills.prompt", J.node(request)))).path("prompt").asText();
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

  IshClient.Tool bindTool(IshClient.Tool tool, String skillName) {
    return tool.requiresSkill(skillName).skillCatalogHandle(facade.handle());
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
    private final IshClient client;
    private final String handle;

    ObjectTable(IshClient client) {
      this.client = client;
      handle = J.translate(() -> client.dataObjectCreate()).handle();
    }

    String handle() {
      return handle;
    }

    String getHandle() {
      return handle;
    }

    int size() {
      return J.translate(() -> J.node(client.dataObjectLen(J.req(DataObjectLenRequest.class, "handle", handle)))).path("count").asInt();
    }

    String store(String text) {
      return J.translate(() -> J.node(client.dataObjectStore(J.req(DataObjectStoreRequest.class, "handle", handle, "text", text)))).path("reference").asText();
    }

    String store(byte[] value) {
      return J.translate(() -> J.node(client.dataObjectStore(J.req(DataObjectStoreRequest.class, "handle", handle, "bytes", unsigned(value))))).path("reference").asText();
    }

    byte[] get(String reference) {
      return bytes(J.translate(() -> J.node(client.dataObjectGet(J.req(DataObjectGetRequest.class, "handle", handle, "reference", reference)))).path("bytes"));
    }

    String getString(String reference) {
      JsonNode text = J.translate(() -> J.node(client.dataObjectGetStr(J.req(DataObjectGetStrRequest.class, "handle", handle, "reference", reference)))).path("text");
      return text.isTextual() ? text.asText() : null;
    }

    boolean contains(String reference) {
      return J.translate(() -> J.node(client.dataObjectContains(J.req(DataObjectContainsRequest.class, "handle", handle, "reference", reference)))).path("contains").asBoolean();
    }

    boolean delete(String reference) {
      return J.translate(() -> J.node(client.dataObjectDelete(J.req(DataObjectDeleteRequest.class, "handle", handle, "reference", reference)))).path("deleted").asBoolean();
    }

    void clear() {
      J.translate(() -> { client.dataObjectClear(J.req(DataObjectClearRequest.class, "handle", handle)); return null; });
    }

    @Override
    public void close() {
      client.invoke("handle.close", Map.of("handle", handle));
    }
  }

  static final class BlobTable implements AutoCloseable {
    record Blob(String reference, JsonNode metadata) {}

    private final IshClient client;
    private final String handle;

    BlobTable(IshClient client) {
      this(client, null, null);
    }

    BlobTable(IshClient client, String directory) {
      this(client, directory, null);
    }

    BlobTable(IshClient client, String directory, Long cacheCapacityBytes) {
      this.client = client;
      handle = J.translate(() -> client.dataBlobCreate(J.req(DataBlobCreateRequest.class, "directory", directory, "cache_capacity_bytes", cacheCapacityBytes))).handle();
    }

    String handle() {
      return handle;
    }

    String getHandle() {
      return handle;
    }

    Blob store(String text) {
      return store(text, null, null);
    }

    Blob store(String text, String mimeType, String filename) {
      return stored(J.translate(() -> J.node(client.dataBlobStore(J.req(DataBlobStoreRequest.class, "handle", handle, "text", text, "mime_type", mimeType, "filename", filename)))));
    }

    Blob store(byte[] value, String mimeType, String filename) {
      return stored(J.translate(() -> J.node(client.dataBlobStore(J.req(DataBlobStoreRequest.class, "handle", handle, "bytes", unsigned(value), "mime_type", mimeType, "filename", filename)))));
    }

    private static Blob stored(JsonNode value) {
      return new Blob(value.path("reference").asText(), value.path("metadata"));
    }

    byte[] get(String reference) {
      return bytes(J.translate(() -> J.node(client.dataBlobGet(J.req(DataBlobGetRequest.class, "handle", handle, "reference", reference)))).path("bytes"));
    }

    JsonNode metadata(String reference) {
      return J.translate(() -> J.node(client.dataBlobMetadata(J.req(DataBlobMetadataRequest.class, "handle", handle, "reference", reference)))).path("metadata");
    }

    boolean contains(String reference) {
      return J.translate(() -> J.node(client.dataBlobContains(J.req(DataBlobContainsRequest.class, "handle", handle, "reference", reference)))).path("contains").asBoolean();
    }

    String getPath(String reference) {
      return J.translate(() -> J.node(client.dataBlobPath(J.req(DataBlobPathRequest.class, "handle", handle, "reference", reference)))).path("path").asText();
    }

    JsonNode cacheStats() {
      return J.translate(() -> J.node(client.dataBlobCacheStats(J.req(DataBlobCacheStatsRequest.class, "handle", handle))));
    }

    void clear() {
      J.translate(() -> { client.dataBlobClear(J.req(DataBlobClearRequest.class, "handle", handle)); return null; });
    }

    @Override
    public void close() {
      client.invoke("handle.close", Map.of("handle", handle));
    }
  }
}

final class LwwScratchpad implements AutoCloseable {
  private final IshClient client;
  private final String handle;

  LwwScratchpad(IshClient client, String nodeId) {
    this.client = client;
    handle = J.translate(() -> client.scratchpadCreate(J.req(ScratchpadCreateRequest.class, "node_id", nodeId))).handle();
  }

  void set(String key, Object value, double timestamp) {
    J.translate(() -> { client.scratchpadSet(J.req(ScratchpadSetRequest.class, "handle", handle, "key", key, "value", value, "timestamp", timestamp)); return null; });
  }

  JsonNode get(String key) {
    JsonNode value = J.translate(() -> J.node(client.scratchpadGet(J.req(ScratchpadGetRequest.class, "handle", handle, "key", key)))).path("value");
    return value.isMissingNode() || value.isNull() ? null : value;
  }

  JsonNode export() {
    return J.translate(() -> J.node(client.scratchpadExport(J.req(ScratchpadExportRequest.class, "handle", handle))));
  }

  int merge(Map<String, ?> entries) {
    return J.translate(() -> J.node(client.scratchpadMerge(J.req(ScratchpadMergeRequest.class, "handle", handle, "entries", entries)))).path("merged").asInt();
  }

  @Override
  public void close() {
    client.invoke("handle.close", Map.of("handle", handle));
  }
}

final class Plan implements AutoCloseable {
  private final IshClient client;
  private final String handle;

  Plan(IshClient client) {
    this.client = client;
    handle = J.translate(() -> client.planCreate()).handle();
  }

  String update(List<JsonNode> steps) {
    return J.translate(() -> J.node(client.planUpdate(J.req(PlanUpdateRequest.class, "handle", handle, "steps", steps)))).path("markdown").asText();
  }

  JsonNode steps() {
    return J.translate(() -> J.node(client.planSteps(J.req(PlanStepsRequest.class, "handle", handle)))).path("steps");
  }

  String toMarkdown() {
    return J.translate(() -> J.node(client.planMarkdown(J.req(PlanMarkdownRequest.class, "handle", handle)))).path("markdown").asText();
  }

  List<JsonNode> agentTools() {
    return EventBus.list(J.translate(() -> J.node(client.planAgentTools(J.req(PlanAgentToolsRequest.class, "handle", handle)))).path("tools"));
  }

  @Override
  public void close() {
    client.invoke("handle.close", Map.of("handle", handle));
  }
}

final class AgentsMdMemory implements AutoCloseable {
  private final IshClient client;
  private final String handle;

  AgentsMdMemory(IshClient client, String path) {
    this.client = client;
    handle = J.translate(() -> client.agentsMdCreate(J.req(AgentsMdCreateRequest.class, "path", path))).handle();
  }

  String load() {
    return J.translate(() -> J.node(client.agentsMdLoad(J.req(AgentsMdLoadRequest.class, "handle", handle)))).path("content").asText();
  }

  void append(String content) {
    J.translate(() -> { client.agentsMdAppend(J.req(AgentsMdAppendRequest.class, "handle", handle, "content", content)); return null; });
  }

  void appendPitfall(String pitfall, String context) {
    J.translate(() -> { client.agentsMdAppendPitfall(J.req(AgentsMdAppendPitfallRequest.class, "handle", handle, "pitfall", pitfall, "context", context)); return null; });
  }

  @Override
  public void close() {
    client.invoke("handle.close", Map.of("handle", handle));
  }
}

final class BM25Index implements AutoCloseable {
  record Hit(int documentId, double score, JsonNode metadata) {}

  private final IshClient client;
  private final String handle;

  BM25Index(IshClient client, Double k1, Double b) {
    this.client = client;
    handle = J.translate(() -> client.bm25Create(J.req(Bm25CreateRequest.class, "k1", k1, "b", b))).handle();
  }

  int documentCount() {
    return J.translate(() -> J.node(client.bm25NumDocs(J.req(Bm25NumDocsRequest.class, "handle", handle)))).path("num_docs").asInt();
  }

  List<String> tokenize(String text) {
    List<String> tokens = new ArrayList<>();
    J.translate(() -> J.node(client.bm25Tokenize(J.req(Bm25TokenizeRequest.class, "handle", handle, "text", text)))).path("tokens").forEach(token -> tokens.add(token.asText()));
    return tokens;
  }

  int addDocument(String text) {
    return addDocument(text, null);
  }

  int addDocument(String text, Object metadata) {
    return J.translate(() -> J.node(client.bm25Add(J.req(Bm25AddRequest.class, "handle", handle, "text", text, "metadata", metadata)))).path("doc_id").asInt();
  }

  List<Hit> search(String query) {
    return search(query, null);
  }

  List<Hit> search(String query, Integer topK) {
    List<Hit> hits = new ArrayList<>();
    J.translate(() -> J.node(client.bm25Search(J.req(Bm25SearchRequest.class, "handle", handle, "query", query, "top_k", topK)))).path("results").forEach(hit -> hits.add(
        new Hit(hit.path("doc_id").asInt(), hit.path("score").asDouble(), hit.hasNonNull("metadata") ? hit.path("metadata") : null)));
    return hits;
  }

  @Override
  public void close() {
    client.invoke("handle.close", Map.of("handle", handle));
  }
}
