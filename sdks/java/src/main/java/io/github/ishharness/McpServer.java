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
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletionStage;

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

  private final IshClient client;
  private final McpProtocol protocol;
  private final String name;
  private final String version;
  private final String instructions;
  private final Map<String, Tool> tools = new LinkedHashMap<>();
  private final Map<String, Resource> resources = new LinkedHashMap<>();
  private final Map<String, ResourceTemplate> templates = new LinkedHashMap<>();
  private final Map<String, Prompt> prompts = new LinkedHashMap<>();
  private final CompletionHandler completionHandler;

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
    this.client = client;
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
    if (actionName.equals("ignore"))
      return java.util.concurrent.CompletableFuture.completedFuture(null);
    if (actionName.equals("respond"))
      return java.util.concurrent.CompletableFuture.completedFuture(
          action.path("response").deepCopy());
    JsonNode id = action.path("id");
    boolean modern = action.path("modern").asBoolean(false);
    if (actionName.equals("complete")) {
      try {
        CompletionStage<?> pending =
            completionHandler == null
                ? java.util.concurrent.CompletableFuture.completedFuture(
                    JSON.createObjectNode()
                        .set(
                            "completion",
                            JSON.createObjectNode().set("values", JSON.createArrayNode())))
                : completionHandler.complete(
                    action.path("reference"), action.path("argument"), action.path("context"));
        return pending.handle(
            (result, error) ->
                error == null
                    ? completeCallbackResult(
                        id,
                        result,
                        "completion",
                        modern,
                        null,
                        null,
                        false,
                        "completion")
                    : protocol.callbackError(id, "completion"));
      } catch (RuntimeException error) {
        return java.util.concurrent.CompletableFuture.completedFuture(
            protocol.callbackError(id, "completion"));
      }
    }
    if (actionName.equals("read_resource")) {
      String uri = action.path("uri").asText();
      String templateUri = action.path("template_uri").asText(null);
      CompletionStage<?> pending;
      Resource resource = resources.get(uri);
      ResourceTemplate template = templates.get(templateUri);
      try {
        if (template != null) pending = template.handler().read(action.path("arguments"));
        else if (resource != null) pending = resource.handler().read(uri);
        else
          return java.util.concurrent.CompletableFuture.completedFuture(
              protocol.callbackError(id, "resource"));
        String mimeType = template != null ? template.mimeType() : resource.mimeType();
        return pending.handle(
            (callbackValue, error) -> {
              if (error != null) return protocol.callbackError(id, "resource");
              try {
                JsonNode normalized = toJsonNode(callbackValue);
                if (callbackValue instanceof byte[] bytes) {
                  var unsignedBytes = JSON.createArrayNode();
                  for (byte value : bytes) unsignedBytes.add(Byte.toUnsignedInt(value));
                  normalized = JSON.createObjectNode()
                      .set("bytes", unsignedBytes);
                  ((com.fasterxml.jackson.databind.node.ObjectNode) normalized)
                      .put("mime_type", mimeType);
                }
                return protocol.completeResult(
                    id, normalized, "resource", modern, uri, null, false, name, version);
              } catch (RuntimeException callbackResultError) {
                return protocol.callbackError(id, "resource");
              }
            });
      } catch (RuntimeException error) {
        return java.util.concurrent.CompletableFuture.completedFuture(
            protocol.callbackError(id, "resource"));
      }
    }
    if (actionName.equals("get_prompt")) {
      Prompt prompt = prompts.get(action.path("name").asText());
      if (prompt == null)
        return java.util.concurrent.CompletableFuture.completedFuture(
          protocol.callbackError(id, "prompt"));
      try {
        return prompt
            .handler()
            .handle(action.path("arguments"))
            .handle(
                (result, error) ->
                    error == null
                        ? completeCallbackResult(
                            id,
                            result,
                            "prompt",
                            modern,
                            null,
                            prompt.description(),
                            false,
                            "prompt")
                        : protocol.callbackError(id, "prompt"));
      } catch (RuntimeException error) {
        return java.util.concurrent.CompletableFuture.completedFuture(
            protocol.callbackError(id, "prompt"));
      }
    }
    Tool tool = tools.get(action.path("name").asText());
    String toolName = action.path("name").asText();
    if (tool == null)
      return java.util.concurrent.CompletableFuture.completedFuture(
          completeToolError(id, "unknown_tool", toolName, modern));
    try {
      return tool.handler()
          .handle(action.path("arguments"))
          .handle(
              (result, error) -> {
                if (error != null)
                  return completeToolError(id, "execution", error.getMessage(), modern);
                JsonNode toolValue = toJsonNode(result);
                return protocol.completeToolValue(
                    id,
                    toolValue,
                    action.path("output_schema").isObject() ? action.path("output_schema") : null,
                    error != null,
                    modern,
                    name,
                    version);
              });
    } catch (RuntimeException error) {
      return java.util.concurrent.CompletableFuture.completedFuture(
          completeToolError(id, "execution", error.getMessage(), modern));
    }
  }

  private JsonNode completeToolError(JsonNode id, String kind, String message, boolean modern) {
    ObjectNode payload = JSON.createObjectNode();
    payload.set("id", id);
    payload.putObject("tool_error").put("kind", kind).put("message", message == null ? "" : message);
    payload.put("modern", modern);
    payload.put("server_name", name);
    payload.put("server_version", version);
    return client.invoke("mcp.server.complete_tool", payload);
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

  private JsonNode completeCallbackResult(
      JsonNode id,
      Object result,
      String kind,
      boolean modern,
      String resourceUri,
      String promptDescription,
      boolean cacheable,
      String failureKind) {
    try {
      return protocol.completeResult(
          id,
          toJsonNode(result),
          kind,
          modern,
          resourceUri,
          promptDescription,
          cacheable,
          name,
          version);
    } catch (RuntimeException callbackResultError) {
      return protocol.callbackError(id, failureKind);
    }
  }
}
