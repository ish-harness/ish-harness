package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Rust-owned skill catalog and progressive-disclosure operations. */
public final class SkillCatalog implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();

  public record SkillInfo(String name, String description) {}

  public record SkillLoadDiagnostic(String path, String message) {}

  public record SkillLoadResult(List<String> loaded, List<SkillLoadDiagnostic> diagnostics) {}

  public record SkillActivationTransition(List<String> activeSkills, List<String> evicted) {}

  public record SkillActivation(
      String name,
      String description,
      String content,
      List<String> activeSkills,
      List<String> evicted) {}

  private final IshClient client;
  private final String handle;
  private boolean closed;

  public SkillCatalog(IshClient client) {
    this.client = Objects.requireNonNull(client, "client");
    this.handle = client.invoke("skills.create", JSON.createObjectNode()).path("handle").asText();
    if (handle.isBlank())
      throw new IshClient.IshException("Rust did not return a skill catalog handle");
  }

  public void register(String name, String description, String content) {
    ensureOpen();
    invoke(
        "skills.register",
        Map.of("handle", handle, "name", name, "description", description, "content", content));
  }

  public SkillLoadResult addSearchPath(String path) {
    ensureOpen();
    JsonNode result = invoke("skills.add_search_path", Map.of("handle", handle, "path", path));
    List<String> loaded = new ArrayList<>();
    result.path("loaded").forEach(item -> loaded.add(item.asText()));
    List<SkillLoadDiagnostic> diagnostics = new ArrayList<>();
    result
        .path("diagnostics")
        .forEach(
            item ->
                diagnostics.add(
                    new SkillLoadDiagnostic(item.path(0).asText(), item.path(1).asText())));
    return new SkillLoadResult(List.copyOf(loaded), List.copyOf(diagnostics));
  }

  public boolean remove(String name) {
    ensureOpen();
    return invoke("skills.remove", Map.of("handle", handle, "name", name))
        .path("removed")
        .asBoolean();
  }

  public String get(String name) {
    ensureOpen();
    JsonNode content = invoke("skills.get", Map.of("handle", handle, "name", name)).get("content");
    return content == null || content.isNull() ? null : content.asText();
  }

  public List<SkillInfo> list() {
    ensureOpen();
    JsonNode items = invoke("skills.list", Map.of("handle", handle)).path("skills");
    List<SkillInfo> skills = new ArrayList<>();
    for (JsonNode item : items)
      skills.add(new SkillInfo(item.path(0).asText(), item.path(1).asText()));
    return List.copyOf(skills);
  }

  public List<String> search(String query, int limit) {
    ensureOpen();
    JsonNode items =
        invoke("skills.search", Map.of("handle", handle, "query", query, "limit", limit))
            .path("skills");
    List<String> names = new ArrayList<>();
    items.forEach(item -> names.add(item.asText()));
    return List.copyOf(names);
  }

  public List<String> search(String query) {
    return search(query, 10);
  }

  public String catalogPrompt(Integer maxItems, String catalogFormat) {
    ensureOpen();
    Map<String, Object> args = new java.util.HashMap<>();
    args.put("handle", handle);
    if (maxItems != null) args.put("max_items", maxItems);
    if (catalogFormat != null) args.put("catalog_format", catalogFormat);
    return invoke("skills.prompt", args).path("prompt").asText();
  }

  public String catalogPrompt(int maxItems) {
    return catalogPrompt(Integer.valueOf(maxItems), null);
  }

  public String catalogPrompt(String catalogFormat) {
    return catalogPrompt(null, catalogFormat);
  }

  public String catalogPrompt() {
    return catalogPrompt(null, null);
  }

  /** Uses Rust to update active-skill recency and apply an optional capacity. */
  public SkillActivationTransition activationTransition(
      List<String> activeSkills, String skillName, Integer maxActive, String action) {
    ensureOpen();
    var args = JSON.createObjectNode();
    args.put("action", action);
    args.set("active_skills", JSON.valueToTree(activeSkills));
    args.put("skill_name", skillName);
    if (maxActive == null) args.putNull("max_active");
    else args.put("max_active", maxActive);
    JsonNode result = client.invoke("skills.activation.transition", args);
    List<String> next = new ArrayList<>();
    result.path("active_skills").forEach(item -> next.add(item.asText()));
    List<String> evicted = new ArrayList<>();
    result.path("evicted").forEach(item -> evicted.add(item.asText()));
    return new SkillActivationTransition(List.copyOf(next), List.copyOf(evicted));
  }

  public SkillActivationTransition activationTransition(
      List<String> activeSkills, String skillName, Integer maxActive) {
    return activationTransition(activeSkills, skillName, maxActive, "activate");
  }

  /** Resolves a skill and applies the shared Rust activation/capacity transition. */
  public SkillActivation activate(String name, List<String> activeSkills, Integer maxActive) {
    ensureOpen();
    ObjectNode payload = JSON.createObjectNode().put("handle", handle).put("name", name);
    payload.set("active_skills", JSON.valueToTree(activeSkills));
    if (maxActive == null) payload.putNull("max_active"); else payload.put("max_active", maxActive);
    JsonNode result = client.invoke("skills.activate_stateless", payload);
    List<String> next = new ArrayList<>();
    result.path("active_skills").forEach(item -> next.add(item.asText()));
    List<String> evicted = new ArrayList<>();
    result.path("evicted").forEach(item -> evicted.add(item.asText()));
    return new SkillActivation(
        result.path("name").asText(), result.path("description").asText(), result.path("content").asText(), List.copyOf(next), List.copyOf(evicted));
  }
  public JsonNode formatActivation(String name, String content, boolean includeContent, List<String> tools, List<String> subagents, boolean memory) {
    return client.invoke("skills.activation.format", JSON.valueToTree(Map.of("name", name, "content", content,
        "include_content", includeContent, "tools", tools, "subagents", subagents, "memory", memory)));
  }

  /** Activate a skill in the Rust catalog and update its shared LRU state. */
  public SkillActivation activateCurrent(String name, Integer maxActive) {
    ensureOpen();
    var payload = JSON.createObjectNode();
    payload.put("handle", handle);
    payload.put("name", name);
    if (maxActive == null) payload.putNull("max_active");
    else payload.put("max_active", maxActive);
    JsonNode result = client.invoke("skills.activate", payload);
    List<String> active = new ArrayList<>();
    result.path("active_skills").forEach(item -> active.add(item.asText()));
    List<String> evicted = new ArrayList<>();
    result.path("evicted").forEach(item -> evicted.add(item.asText()));
    return new SkillActivation(
        result.path("name").asText(),
        result.path("description").asText(),
        result.path("content").asText(),
        List.copyOf(active),
        List.copyOf(evicted));
  }

  public SkillActivation activateCurrent(String name) {
    return activateCurrent(name, null);
  }

  public List<String> activeSkills() {
    ensureOpen();
    List<String> active = new ArrayList<>();
    invoke("skills.active", Map.of("handle", handle))
        .path("active_skills")
        .forEach(item -> active.add(item.asText()));
    return List.copyOf(active);
  }

  public List<String> deactivateCurrent(String name) {
    ensureOpen();
    List<String> active = new ArrayList<>();
    invoke("skills.deactivate", Map.of("handle", handle, "name", name))
        .path("active_skills")
        .forEach(item -> active.add(item.asText()));
    return List.copyOf(active);
  }

  public List<String> listFiles(String skillDirectory, String subdirectory) {
    ensureOpen();
    JsonNode items =
        invoke("skills.list_files", Map.of("skill_dir", skillDirectory, "subdir", subdirectory))
            .path("files");
    List<String> files = new ArrayList<>();
    items.forEach(item -> files.add(item.asText()));
    return List.copyOf(files);
  }

  /** Lists skill references using Rust's default subdirectory. */
  public List<String> listFiles(String skillDirectory) {
    ensureOpen();
    JsonNode items = invoke("skills.list_files", Map.of("skill_dir", skillDirectory)).path("files");
    List<String> files = new ArrayList<>();
    items.forEach(item -> files.add(item.asText()));
    return List.copyOf(files);
  }

  public String readReference(String skillDirectory, String skillName, String relativePath) {
    ensureOpen();
    return invoke(
            "skills.read_reference",
            Map.of(
                "skill_dir", skillDirectory,
                "skill_name", skillName,
                "relative_path", relativePath))
        .path("content")
        .asText();
  }

  public JsonNode parseMarkdown(String content) {
    ensureOpen();
    return invoke("skills.parse_markdown", Map.of("content", content));
  }

  /** Adds Rust-owned progressive-disclosure tools to a request. */
  public List<JsonNode> agentTools(Integer maxActive) {
    ensureOpen();
    var payload = JSON.createObjectNode();
    payload.put("handle", handle);
    if (maxActive == null) payload.putNull("max_active");
    else payload.put("max_active", maxActive);
    List<JsonNode> tools = new ArrayList<>();
    client
        .invoke("skills.agent_tools", JSON.valueToTree(payload))
        .path("tools")
        .forEach(tools::add);
    return List.copyOf(tools);
  }

  public List<JsonNode> agentTools() {
    return agentTools(null);
  }

  /** Bind callback or Rust-operation tool metadata to this catalog's activation state. */
  public IshClient.AgentToolOptions bindTool(
      IshClient.AgentToolOptions options, String skillName) {
    ensureOpen();
    Objects.requireNonNull(options, "options");
    if (Objects.requireNonNull(skillName, "skillName").isBlank())
      throw new IllegalArgumentException("skillName must not be blank");
    if (list().stream().noneMatch(skill -> skill.name().equals(skillName)))
      throw new IllegalArgumentException("Skill '" + skillName + "' not found");
    return options.requiresSkill(skillName).skillCatalogHandle(handle);
  }

  public IshClient.AgentRequest attachTools(IshClient.AgentRequest request) {
    return attachTools(request, null);
  }

  public IshClient.AgentRequest attachTools(IshClient.AgentRequest request, Integer maxActive) {
    ensureOpen();
    Objects.requireNonNull(request, "request");
    request
        .skillCatalogHandle(handle)
        .systemPrompt(invoke("skills.attach_prompt", Map.of(
            "prompt", request.currentSystemPrompt(), "catalog_prompt", catalogPrompt()))
            .path("prompt").asText());
    agentTools(maxActive).forEach(request::operationTool);
    return request;
  }

  @Override
  public void close() {
    if (closed) return;
    invoke("handle.close", Map.of("handle", handle));
    closed = true;
  }

  private void ensureOpen() {
    if (closed) throw new IllegalStateException("SkillCatalog is closed");
  }

  private JsonNode invoke(String operation, Map<String, ?> payload) {
    return client.invoke(operation, JSON.valueToTree(payload));
  }
}
