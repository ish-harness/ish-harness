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
  private static Client client;

  private Host() {}

  /** The one client of the runner. */
  public static synchronized Client client() {
    if (client == null) {
      client = Client.open(new ClientOptions());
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
      return new InvokeError(error.getMessage(), emptyToNull(error.code), empty ? null : details, cause == null ? null : cause.getMessage());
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

  /** The code of an error as the runner reports it: no code is null. */
  public static String emptyToNull(String code) {
    return code == null || code.isEmpty() ? null : code;
  }

  public static JsonNode toJson(Object value) {
    return Dispatch.toJson(value);
  }

  /** The typed call of one operation: the payload becomes the SDK's request type, the typed response comes back as JSON. */
  public static JsonNode call(String operation, JsonNode payload) {
    String name = operation.equals("mcp.transport.close") || operation.equals("events.durable_mailbox.close") ? "handle.close" : operation;
    Optional<JsonNode> answer;
    try {
      answer = Dispatch.call(client(), name, payload);
    } catch (IshException error) {
      if (Dispatch.UNREPRESENTABLE.equals(error.code)) {
        return raw(name, payload);
      }
      throw error;
    }
    if (answer.isPresent()) {
      return answer.get();
    }
    if (name.equals("agent.run")) {
      return runAgent(payload, new AgentHandlers(), null);
    }
    return raw(name, payload);
  }

  /** One operation sent to the Rust core as the JSON it was given, for the probes the SDK's typed API cannot carry: an
   * operation Rust keeps internal (the SDK has no method for it) or a value of another JSON type than the request
   * member declares. Rust's own answer, or its own refusal, is what the probe observes. */
  public static JsonNode raw(String operation, JsonNode payload) {
    return Dispatch.raw(client(), operation, payload);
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
      out.set("code", (error.code.isEmpty() ? F.nullNode() : F.textNode(error.code)));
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

  /** One agent run with the handlers given; the typed response as JSON. */
  public static JsonNode runAgent(JsonNode request, AgentHandlers handlers, Cancellation cancel) {
    AgentRunRequest typedRequest;
    try {
      typedRequest = agentRequest(request);
    } catch (IshException error) {
      return raw("agent.run", request);
    }
    return toJson(client().agentRun(typedRequest, handlers, cancel));
  }

  /** One streamed agent run: `onEvent` sees every event as it is pulled; the run's response (null node after an early stop). */
  public static JsonNode streamAgent(JsonNode request, AgentHandlers handlers, Cancellation cancel, java.util.function.Consumer<JsonNode> onEvent) {
    AgentStream stream = client().agentStream(agentRequest(request), handlers, cancel);
    IshException failure = null;
    try {
      for (Optional<Map<String, JsonNode>> event = stream.next(); event.isPresent(); event = stream.next()) {
        ObjectNode object = F.objectNode();
        event.get().forEach(object::set);
        onEvent.accept(object);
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
    try {
      stream.close();
    } catch (IshException ignored) {
      // closing after a failure only releases the handle
    }
    if (failure != null) {
      throw failure;
    }
    if (resultFailure != null) {
      throw resultFailure;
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
    return new AgentHandlers(List.of(), List.of(), List.of(), Map.of(), Optional.ofNullable(stream), Optional.ofNullable(lifecycle), Optional.ofNullable(model), Optional.empty(), Optional.ofNullable(policy), Optional.empty());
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
          tools.add(new HostTool(typed(ToolDescriptor.class, descriptor), tool));
        }
      }
      request.set("tools", kept);
    }
    JsonNode flows = request.remove("workflows");
    List<HostWorkflow> workflows = new ArrayList<>();
    if (flows != null && flows.isArray()) {
      for (JsonNode descriptor : flows) {
        workflows.add(new HostWorkflow(typed(ToolDescriptor.class, descriptor), tool));
      }
    }
    JsonNode hosted = request.remove("host_subagents");
    if (hosted != null && hosted.isArray()) {
      for (JsonNode descriptor : hosted) {
        subagents.add(new HostSubagent(typed(HostSubagentDescriptor.class, descriptor), subagent));
      }
    }
    request.remove("registered_tools");
    return new AgentHandlers(tools, workflows, subagents, given.hostPersistence(), given.stream(), given.lifecycle(), given.model(), given.draftModel(), given.policyDecision(), given.toolStages());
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
