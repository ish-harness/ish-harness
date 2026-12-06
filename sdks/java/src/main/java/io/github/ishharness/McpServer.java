package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.NullNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletionStage;
import java.util.function.Function;

/** Host-callback MCP server adapter; Rust performs request dispatch and response encoding. */
public final class McpServer {
  private static final ObjectMapper JSON = new ObjectMapper();

  @FunctionalInterface
  public interface Handler {
    CompletionStage<?> handle(JsonNode arguments);
  }

  @FunctionalInterface
  public interface ResourceHandler {
    CompletionStage<?> read(String uri);
  }

  @FunctionalInterface
  public interface ResourceTemplateHandler {
    CompletionStage<?> read(JsonNode arguments);
  }

  @FunctionalInterface
  public interface CompletionHandler {
    CompletionStage<?> complete(JsonNode reference, JsonNode argument, JsonNode context);
  }

  public record Tool(
      String name,
      Handler handler,
      String description,
      JsonNode inputSchema,
      JsonNode outputSchema) {}

  public record Resource(
      String uri, String name, ResourceHandler handler, String description, String mimeType) {}

  public record ResourceTemplate(
      String uriTemplate,
      String name,
      ResourceTemplateHandler handler,
      String description,
      String mimeType) {}

  public record Prompt(
      String name, Handler handler, List<JsonNode> arguments, String description) {}

  private final McpProtocol protocol;
  private final String name;
  private final String version;
  private final String instructions;
  private final Map<String, Tool> tools = new LinkedHashMap<>();
  private final Map<String, Resource> resources = new LinkedHashMap<>();
  private final Map<String, ResourceTemplate> templates = new LinkedHashMap<>();
  private final Map<String, Prompt> prompts = new LinkedHashMap<>();
  private final CompletionHandler completionHandler;
  private final Map<String, Function<JsonNode, CompletionStage<?>>> callbacks = new HashMap<>();

  public McpServer(
      IshClient client,
      List<Tool> tools,
      List<Resource> resources,
      List<ResourceTemplate> resourceTemplates,
      List<Prompt> prompts,
      String name,
      String version,
      String instructions,
      CompletionHandler completionHandler) {
    this.protocol = new McpProtocol(client);
    this.name = name;
    this.version = version;
    this.instructions = instructions;
    if (tools != null) tools.forEach(tool -> this.tools.put(tool.name(), tool));
    if (resources != null)
      resources.forEach(resource -> this.resources.put(resource.uri(), resource));
    if (resourceTemplates != null)
      resourceTemplates.forEach(template -> this.templates.put(template.uriTemplate(), template));
    if (prompts != null) prompts.forEach(prompt -> this.prompts.put(prompt.name(), prompt));
    this.completionHandler = completionHandler;
    this.tools.values().forEach(tool -> callbacks.putIfAbsent("tool:" + tool.name(), action -> tool.handler().handle(action.path("arguments"))));
    this.resources.values().forEach(resource -> callbacks.putIfAbsent("resource:" + resource.uri(), action -> resource.handler().read(resource.uri()).thenApply(value -> resourceResult(value, resource.mimeType()))));
    this.templates.values().forEach(template -> callbacks.putIfAbsent("template:" + template.uriTemplate(), action -> template.handler().read(action.path("arguments")).thenApply(value -> resourceResult(value, template.mimeType()))));
    this.prompts.values().forEach(prompt -> callbacks.putIfAbsent("prompt:" + prompt.name(), action -> prompt.handler().handle(action.path("arguments"))));
    if (completionHandler != null)
      callbacks.putIfAbsent("completion", action -> completionHandler.complete(action.path("reference"), action.path("argument"), action.path("context")));
  }

  public McpServer(IshClient client) {
    this(client, List.of(), List.of(), List.of(), List.of(), null, null, null, null);
  }

  public CompletionStage<JsonNode> handleRequest(JsonNode request) {
    JsonNode action =
        protocol.serverDispatch(
            request,
            toolDescriptors(),
            resourceDescriptors(),
            templateDescriptors(),
            promptDescriptors(),
            instructions,
            name,
            version);
    String actionName = action.path("action").asText();
    if (actionName.equals("ignore") || actionName.equals("respond"))
      return java.util.concurrent.CompletableFuture.completedFuture(
          actionName.equals("ignore") ? null : action.path("response").deepCopy());
    return invokeCallback(action)
        .handle((result, error) -> protocol.completeCallback(
            action,
            error == null ? toJsonNode(result) : JSON.getNodeFactory().nullNode(),
            error == null ? null : error.getMessage(),
            name,
            version));
  }

  private CompletionStage<?> invokeCallback(JsonNode action) {
    Function<JsonNode, CompletionStage<?>> callback = callbacks.get(action.path("callback_id").asText());
    if (callback == null)
      return java.util.concurrent.CompletableFuture.failedFuture(new IllegalStateException("MCP callback is not registered"));
    try { return callback.apply(action); }
    catch (RuntimeException error) { return java.util.concurrent.CompletableFuture.failedFuture(error); }
  }

  private static JsonNode resourceResult(Object value, String mimeType) {
    if (!(value instanceof byte[] bytes)) return toJsonNode(value);
    var unsignedBytes = JSON.createArrayNode();
    for (byte item : bytes) unsignedBytes.add(Byte.toUnsignedInt(item));
    ObjectNode result = JSON.createObjectNode();
    result.set("bytes", unsignedBytes);
    result.put("mime_type", mimeType);
    return result;
  }

  public void runStdio(InputStream input, OutputStream output) throws IOException {
    var reader = new BufferedReader(new InputStreamReader(input, StandardCharsets.UTF_8));
    var writer =
        new java.io.BufferedWriter(new java.io.OutputStreamWriter(output, StandardCharsets.UTF_8));
    String line;
    while ((line = reader.readLine()) != null) {
      JsonNode response;
      JsonNode rawAction = protocol.serverDispatchRaw(line, name, version);
      JsonNode rawError = rawAction.path("response").path("error");
      if (rawError.path("code").asInt() == -32700) response = rawAction.path("response");
      else response = handleRequest(JSON.readTree(line)).toCompletableFuture().join();
      if (response != null) {
        writer.write(response.toString());
        writer.newLine();
        writer.flush();
      }
    }
  }

  public void runStdio() throws IOException {
    runStdio(System.in, System.out);
  }

  private List<JsonNode> toolDescriptors() {
    ArrayList<JsonNode> result = new ArrayList<>();
    for (Tool tool : tools.values()) {
      ObjectNode value =
          JSON.createObjectNode().put("name", tool.name());
      if (tool.description() != null) value.put("description", tool.description());
      if (tool.inputSchema() != null) value.set("inputSchema", tool.inputSchema().deepCopy());
      if (tool.outputSchema() != null) value.set("outputSchema", tool.outputSchema().deepCopy());
      result.add(value);
    }
    return result;
  }

  private List<JsonNode> resourceDescriptors() {
    return resources.values().stream()
        .map(
            resource -> {
              ObjectNode value =
                  JSON.createObjectNode().put("uri", resource.uri()).put("name", resource.name());
              if (resource.description() != null) value.put("description", resource.description());
              if (resource.mimeType() != null) value.put("mimeType", resource.mimeType());
              return (JsonNode) value;
            })
        .toList();
  }

  private List<JsonNode> templateDescriptors() {
    return templates.values().stream()
        .map(
            template -> {
              ObjectNode value =
                  JSON.createObjectNode()
                      .put("uriTemplate", template.uriTemplate())
                      .put("name", template.name());
              if (template.description() != null) value.put("description", template.description());
              if (template.mimeType() != null) value.put("mimeType", template.mimeType());
              return (JsonNode) value;
            })
        .toList();
  }

  private List<JsonNode> promptDescriptors() {
    return prompts.values().stream()
        .map(
            prompt -> {
              ObjectNode value = JSON.createObjectNode().put("name", prompt.name());
              ArrayNode arguments = JSON.createArrayNode();
              if (prompt.arguments() != null) prompt.arguments().forEach(arguments::add);
              value.set("arguments", arguments);
              if (prompt.description() != null) value.put("description", prompt.description());
              return (JsonNode) value;
            })
        .toList();
  }

  private static ArrayNode textContent(String text) {
    return JSON.createArrayNode()
        .add(JSON.createObjectNode().put("type", "text").put("text", text));
  }

  private static JsonNode toJsonNode(Object value) {
    if (value == null) return NullNode.instance;
    if (value instanceof JsonNode node) return node.deepCopy();
    return JSON.valueToTree(value);
  }

}
