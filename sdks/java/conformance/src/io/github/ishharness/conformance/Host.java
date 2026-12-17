package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.JsonNodeFactory;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.*;
import java.util.*;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.function.Function;

/** The Java runner's glue over the generated SDK: one shared client, the typed call of an operation from a JSON payload
 * (Dispatch, generated), the coded error shape every probe reads and the host handlers (tools, host model, lifecycle,
 * policy decision) every agent probe builds from a plain function. Mirrors sdks/conformance/rust/src/host.rs. */
public final class Host {
  public static final ObjectMapper MAPPER = new ObjectMapper();
  public static final JsonNodeFactory F = JsonNodeFactory.instance;
  private static IshClient client;

  private Host() {}

  /** The one client of the runner. */
  public static synchronized IshClient client() {
    if (client == null) {
      client = IshClient.open(new ClientOptions());
    }
    return client;
  }

  /** An SDK error as the probes read it: the SDK's message, code and details, and the host error that caused it. */
  public static final class InvokeError extends RuntimeException {
    public final String message;
    public final String code;
    public final JsonNode details;
    public final String cause;

    public InvokeError(String message) {
      this(message, null, null, null);
    }

    public InvokeError(String message, String code, JsonNode details, String cause) {
      super(message);
      this.message = message;
      this.code = code;
      this.details = details;
      this.cause = cause;
    }

    public static InvokeError from(IshException error) {
      JsonNode details = detailsNode(error);
      boolean empty = details == null || details.isNull() || (details.isObject() && details.isEmpty());
      Throwable cause = error.getCause();
      return new InvokeError(error.getMessage(), error.code.orElse(null), empty ? null : details, cause == null ? null : cause.getMessage());
    }
  }

  /** The SDK type `type` from JSON (an invalid value fails with the SDK's invalid_argument error). */
  public static <T> T typed(Class<T> type, JsonNode value) {
    return Dispatch.typed(type, value);
  }

  /** An SDK value as JSON. */
  /** The details of an error as a JSON object. */
  public static JsonNode detailsNode(IshException error) {
    ObjectNode out = F.objectNode();
    error.details.forEach(out::set);
    return out;
  }

  public static JsonNode toJson(Object value) {
    return Dispatch.toJson(value);
  }

  /** The typed call of one operation: the payload becomes the SDK's request type, the typed response comes back as JSON. */
  public static JsonNode call(String operation, JsonNode payload) {
    String name = operation;
    Optional<JsonNode> answer = Dispatch.call(client(), name, payload);
    if (answer.isPresent()) {
      return answer.get();
    }
    if (name.equals("agent.run")) {
      return runAgent(payload, new AgentHandlers(), null);
    }
    JsonNode entry = entryOperation(name, payload);
    if (entry != null) {
      return entry;
    }
    throw new IllegalStateException("the typed SDK has no method for the operation " + name + "; change the case to use the public SDK path");
  }

  /** A call whose SDK error is an InvokeError. */
  public static JsonNode invoke(String operation, JsonNode payload) {
    try {
      return call(operation, payload);
    } catch (IshException error) {
      throw InvokeError.from(error);
    }
  }

  /** {"ok": true, "data"} or the error envelope of a call, for the probes that read a whole envelope. */
  public static ObjectNode envelope(java.util.function.Supplier<JsonNode> call) {
    ObjectNode out = F.objectNode();
    try {
      JsonNode data = call.get();
      out.put("ok", true);
      out.set("data", data);
    } catch (IshException error) {
      out.put("ok", false);
      out.put("error", error.getMessage());
      out.set("code", error.code.<JsonNode>map(F::textNode).orElse(F.nullNode()));
      if (!error.details.isEmpty()) {
        out.set("details", detailsNode(error));
      }
    }
    return out;
  }

  /** The envelope of one typed operation call. */
  public static ObjectNode callEnvelope(String operation, JsonNode payload) {
    return envelope(() -> call(operation, payload));
  }

  /** The typed agent request of a JSON payload; a model given as a bare string is the SDK's `ModelConfig.fromName`. */
  public static AgentRunRequest agentRequest(JsonNode request) {
    JsonNode copy = request.deepCopy();
    if (copy.isObject() && copy.path("model").isTextual()) {
      ((ObjectNode) copy).set("model", toJson(ModelConfig.fromName(copy.path("model").asText())));
    }
    return typed(AgentRunRequest.class, copy);
  }

  private static final java.util.List<AutoCloseable> ATTACHED = java.util.Collections.synchronizedList(new java.util.ArrayList<>());

  /** The operations only a handle-bound entry exposes, called through that typed entry with no host handlers; null for any other operation. */
  private static JsonNode entryOperation(String name, JsonNode payload) {
    String handle = payload.path("handle").asText();
    ObjectNode body = ((ObjectNode) payload).deepCopy();
    body.remove("handle");
    java.util.Map<String, ToolHandler> none = new java.util.HashMap<>();
    return switch (name) {
      case "a2a.message.send" -> {
        A2ARouter router = A2ARouter.attach(client(), handle);
        ATTACHED.add(router);
        yield toJson(router.send(typed(A2aMessageSendRequest.class, body), none));
      }
      case "acp.serve_rpc" -> {
        ACPServer server = ACPServer.attach(client(), handle);
        ATTACHED.add(server);
        yield toJson(server.serveRpc(typed(AcpServeRpcRequest.class, body), none));
      }
      case "mcp.server.handle" -> {
        McpServer server = McpServer.attach(client(), handle);
        ATTACHED.add(server);
        yield toJson(server.handle(typed(McpServerHandleRequest.class, body), none));
      }
      case "mcp.server.serve_stdio" -> {
        McpServer server = McpServer.attach(client(), handle);
        ATTACHED.add(server);
        yield toJson(server.serveStdio(typed(McpServerServeStdioRequest.class, body), none));
      }
      default -> null;
    };
  }

  /** One agent run with the handlers given; the typed response as JSON. */
  public static JsonNode runAgent(JsonNode request, AgentHandlers handlers, Cancellation cancel) {
    return toJson(client().agentRun(agentRequest(request), handlers, cancel));
  }

  /** One agent run in the async form (Rust serves an asynchronous call's handlers concurrently, a blocking call's one at a time). */
  public static JsonNode runAgentAsync(JsonNode request, AgentHandlers handlers, Cancellation cancel) {
    try {
      return toJson(client().agentRunAsync(agentRequest(request), handlers, cancel).join());
    } catch (java.util.concurrent.CompletionException error) {
      throw error.getCause() instanceof RuntimeException cause ? cause : error;
    }
  }

  /** One streamed agent run: `onEvent` sees every event as it is pulled; the run's response (null node after an early stop). */
  public static JsonNode streamAgent(JsonNode request, AgentHandlers handlers, Cancellation cancel, java.util.function.Consumer<JsonNode> onEvent) {
    AgentStream stream = client().agentStream(agentRequest(request), handlers, cancel);
    IshException failure = null;
    try {
      for (Optional<StreamEvent> event = stream.next(); event.isPresent(); event = stream.next()) {
        onEvent.accept(toJson(event.get()));
      }
    } catch (IshException error) {
      failure = error;
    }
    Optional<AgentRunResponse> result = Optional.empty();
    IshException resultFailure = null;
    try {
      result = stream.result();
    } catch (IshException error) {
      resultFailure = error;
    }
    IshException closeFailure = null;
    try {
      stream.close();
    } catch (IshException error) {
      closeFailure = error;
    }
    if (failure != null) {
      throw failure;
    }
    if (resultFailure != null) {
      throw resultFailure;
    }
    if (closeFailure != null) {
      throw closeFailure;
    }
    return result.map(Host::toJson).orElse(F.nullNode());
  }

  // ---- handlers from plain functions ----

  /** A blocking host handler (tool, workflow step, subagent, MCP handler, ...): name and arguments in, a JSON value out. */
  public static ToolHandler toolHandler(BiFunctionX<String, JsonNode, JsonNode> handler) {
    return ToolHandler.blocking((name, arguments, cancel) -> handler.apply(name, arguments));
  }

  /** A host model: the request as JSON in, the response as JSON out. */
  public static ModelHandler modelHandler(Function<JsonNode, JsonNode> handler) {
    return ModelHandler.blocking((request, chunks, cancel) -> typed(ModelResponse.class, handler.apply(toJson(request))));
  }

  /** A host lifecycle hook: the request as JSON in, the replacement context (null node: none) out. */
  public static LifecycleHandler lifecycleHandler(Function<JsonNode, JsonNode> handler) {
    return LifecycleHandler.blocking((request, cancel) -> handler.apply(toJson(request)));
  }

  /** A host policy decision: the request as JSON in, the decision out. */
  public static PolicyDecisionHandler policyHandler(Function<JsonNode, JsonNode> handler) {
    return PolicyDecisionHandler.blocking((request, cancel) -> handler.apply(request));
  }

  /** A function that may throw. */
  @FunctionalInterface
  public interface BiFunctionX<A, B, R> {
    R apply(A first, B second) throws Exception;
  }

  /** Handlers holding only the stream, lifecycle, model and policy handlers given (each may be null). */
  public static AgentHandlers handlers(StreamHandler stream, LifecycleHandler lifecycle, ModelHandler model, PolicyDecisionHandler policy) {
    return new AgentHandlers().withStream(stream).withLifecycle(lifecycle).withModel(model).withPolicyDecision(policy);
  }

  /** Moves the host tools (descriptors without an `operation`) and the host subagents out of the request into the
   * handlers; the SDK composes `registered_tools` and the callback order from them. */
  public static AgentHandlers hostPrimitives(ObjectNode request, AgentHandlers given, List<HostTool> tools, List<HostSubagent> subagents, ToolHandler tool, ToolHandler subagent) {
    JsonNode listed = request.get("tools");
    if (listed != null && listed.isArray()) {
      ArrayNode kept = F.arrayNode();
      for (JsonNode descriptor : listed) {
        if (descriptor.hasNonNull("operation")) {
          kept.add(descriptor);
        } else {
          tools.add(new HostTool().withDescriptor(typed(ToolDescriptor.class, descriptor)).withHandler(tool));
        }
      }
      request.set("tools", kept);
    }
    JsonNode flows = request.remove("workflows");
    List<HostWorkflow> workflows = new ArrayList<>();
    if (flows != null && flows.isArray()) {
      for (JsonNode descriptor : flows) {
        workflows.add(new HostWorkflow().withDescriptor(typed(ToolDescriptor.class, descriptor)).withHandler(tool));
      }
    }
    JsonNode hosted = request.remove("host_subagents");
    if (hosted != null && hosted.isArray()) {
      for (JsonNode descriptor : hosted) {
        subagents.add(new HostSubagent().withDescriptor(typed(HostSubagentDescriptor.class, descriptor)).withHandler(subagent));
      }
    }
    request.remove("registered_tools");
    return given.withTools(tools).withWorkflows(workflows).withHostSubagents(subagents);
  }

  // ---- an in-memory host storage connector ----

  /** A host-owned record map served as a persistence storage connector (the connector bridge of every SDK). */
  public static final class MemoryConnector {
    private final Map<String, JsonNode> rows = new ConcurrentHashMap<>();

    private static String slot(String collection, String key) {
      return collection + "\u0000" + key;
    }

    public JsonNode get(String collection, String key) {
      return rows.get(slot(collection, key));
    }

    public void put(String collection, String key, JsonNode record) {
      rows.put(slot(collection, key), record);
    }

    private List<JsonNode> all(String collection) {
      List<JsonNode> out = new ArrayList<>();
      rows.forEach((slot, row) -> {
        if (slot.startsWith(collection + "\u0000")) {
          out.add(row);
        }
      });
      return out;
    }

    private static int compare(JsonNode left, JsonNode right) {
      if (left == null || right == null) {
        return left == right ? 0 : left == null ? -1 : 1;
      }
      if (left.isNumber() && right.isNumber()) {
        return Double.compare(left.asDouble(), right.asDouble());
      }
      return left.asText().compareTo(right.asText());
    }

    /** The storage handler: one StorageRequest in, the answer out. */
    public StorageHandler handler() {
      return StorageHandler.blocking((request, cancel) -> serve(toJson(request)));
    }

    public JsonNode serve(JsonNode request) {
      String operation = request.path("op").asText("");
      String collection = request.path("collection").asText("");
      String key = request.path("key").asText("");
      switch (operation) {
        case "get":
          return Optional.ofNullable(get(collection, key)).orElse(F.nullNode());
        case "put":
          put(collection, key, request.get("record"));
          return F.nullNode();
        case "put_if": {
          String slot = slot(collection, key);
          JsonNode existing = rows.get(slot);
          JsonNode expected = request.get("expected_revision");
          boolean hasExpected = expected != null && !expected.isNull();
          boolean allowed;
          if ((existing != null) != hasExpected) {
            allowed = existing == null && !hasExpected;
          } else if (existing == null) {
            allowed = true;
          } else {
            allowed = existing.path("revision").asLong(-1) == expected.asLong(-2);
          }
          if (allowed) {
            rows.put(slot, request.get("record"));
          }
          return F.booleanNode(allowed);
        }
        case "query":
        case "scan": {
          List<JsonNode> out = new ArrayList<>();
          JsonNode filters = request.get("filters");
          for (JsonNode row : all(collection)) {
            boolean keep = true;
            if (filters != null && filters.isObject()) {
              for (Iterator<Map.Entry<String, JsonNode>> it = filters.fields(); it.hasNext();) {
                Map.Entry<String, JsonNode> filter = it.next();
                keep &= filter.getValue().equals(row.get(filter.getKey()));
              }
            }
            if (keep) {
              out.add(row);
            }
          }
          JsonNode orderBy = request.get("order_by");
          if (orderBy != null && orderBy.isTextual()) {
            String field = orderBy.asText();
            out.sort((a, b) -> {
              int order = compare(a.get(field), b.get(field));
              return order != 0 ? order : compare(a.get("key"), b.get("key"));
            });
            if (request.path("descending").asBoolean(false)) {
              Collections.reverse(out);
            }
          }
          JsonNode limit = request.get("limit");
          ArrayNode array = F.arrayNode();
          int max = limit != null && limit.canConvertToInt() ? limit.asInt() : Integer.MAX_VALUE;
          out.stream().limit(max).forEach(array::add);
          return array;
        }
        case "delete":
          return F.booleanNode(rows.remove(slot(collection, key)) != null);
        default:
          throw new IshException("unsupported storage operation " + operation, "", java.util.Map.of());
      }
    }
  }
}
