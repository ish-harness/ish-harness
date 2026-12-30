package io.github.ishharness.conformance;

import io.github.ishharness.*;
import io.github.ishharness.errors.*;
import io.github.ishharness.types.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.JsonNodeFactory;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.*;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.function.BiFunction;
import java.util.function.Function;

/** The Java runner's glue over the generated SDK: the typed call of an operation from a JSON payload (Dispatch, generated, over
 * the SDK's internal operation layer), the coded error shape every probe reads and the host handlers (tools, host model,
 * lifecycle, policy decision) every agent probe builds from a plain function (Raw, the runner's completion kernel). The SDK has
 * no client: every call reaches the process's native library. Mirrors sdks/conformance/rust/src/host.rs. */
public final class Host {
  public static final ObjectMapper MAPPER = new ObjectMapper();
  public static final JsonNodeFactory F = JsonNodeFactory.instance;

  private Host() {}

  /** An SDK error as the probes read it: the SDK's message, code and details, and the host error that caused it. */
  public static final class InvokeError extends RuntimeException {
    public final String message;
    public final String code;
    public final JsonNode details;
    public final String cause;
    /** The typed request could not hold the payload, so nothing was sent. */
    public boolean unholdable;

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

    public static InvokeError from(IshError error) {
      JsonNode details = detailsNode(error);
      boolean empty = details == null || details.isNull() || (details.isObject() && details.isEmpty());
      Throwable cause = error.getCause();
      InvokeError out = new InvokeError(error.getMessage(), error.getCode(), empty ? null : details, cause == null ? null : cause.getMessage());
      out.unholdable = error instanceof Unholdable;
      return out;
    }
  }

  /** An error with a message and no code, as a host function raises it. */
  public static IshError hostError(String message) {
    return new IshError(message, java.util.Optional.empty(), java.util.Map.of(), null);
  }

  /** The code of an SDK error (null when Rust sent none). */
  public static String codeOf(IshError error) {
    return error.getCode();
  }

  /** The base64 text of a JSON array of byte values (the wire form of binary data). */
  public static String base64(JsonNode bytes) {
    byte[] out = new byte[bytes.size()];
    for (int index = 0; index < out.length; index++) {
      out[index] = (byte) bytes.get(index).asInt();
    }
    return Base64.getEncoder().encodeToString(out);
  }

  /** A persistence store whose records the host stores: the connector members of Persistence set from a JSON object. */
  public static Persistence connector(java.util.function.Function<StorageRequest, Object> storage, JsonNode options) {
    PersistenceOptions given = new PersistenceOptions().withStorage(storage);
    if (options.has("mode")) given.withMode(WalMode.of(options.get("mode").asText()));
    if (options.has("capacity")) given.withCapacity(options.get("capacity").asLong());
    if (options.has("overflow_policy")) given.withOverflowPolicy(WalOverflowPolicy.of(options.get("overflow_policy").asText()));
    if (options.has("workflow_adapter")) given.withWorkflowAdapter(options.get("workflow_adapter").asBoolean());
    if (options.has("connector_methods")) {
      List<StorageMethod> methods = new ArrayList<>();
      options.get("connector_methods").forEach(method -> methods.add(new StorageMethod(method.asText())));
      given.withConnectorMethods(methods);
    }
    return new Persistence(given);
  }

  /** The SDK type `type` from JSON (an invalid value fails with the SDK's invalid_argument error). */
  public static <T> T typed(Class<T> type, JsonNode value) {
    return Dispatch.typed(type, value);
  }

  /** The raw details of an error as a JSON object; a reading Rust refuses shows as {@code {"refused": code}}, never as no details. */
  public static JsonNode detailsNode(IshError error) {
    ObjectNode out = F.objectNode();
    try {
      error.getRawDetails().forEach(out::set);
    } catch (IshError refused) {
      out.put("refused", refused.getCode());
    }
    return out;
  }

  /** An SDK value as JSON. */
  public static JsonNode toJson(Object value) {
    if (value == null) {
      return F.nullNode();
    }
    if (value instanceof JsonNode node) {
      return node;
    }
    if (value instanceof List<?> list) {
      com.fasterxml.jackson.databind.node.ArrayNode out = F.arrayNode();
      list.forEach(item -> out.add(toJson(item)));
      return out;
    }
    if (value instanceof Map<?, ?> map) {
      ObjectNode out = F.objectNode();
      map.forEach((key, item) -> out.set(String.valueOf(key), toJson(item)));
      return out;
    }
    try {
      return Dispatch.toJson(value);
    } catch (NullPointerException notRegistered) {
      // not a type of the operation layer (a public value class, a plain value): its own Jackson serialization
      return MAPPER.valueToTree(value);
    }
  }

  /** The entry-only operations (served through the handler-taking entry point) and their response types. */
  private static final Map<String, Class<?>> ENTRY_ONLY = Map.of(
      "a2a.message.send", A2aMessageSendResponse.class,
      "mcp.server.handle", McpServerHandleResponse.class,
      "mcp.server.serve_stdio", McpServerServeStdioResponse.class);

  /** The request members the generated request codecs encode but do not decode (a handle of an SDK object): a request JSON that
   * carries one loses it in `Dispatch.typed` (handoff-0.2.0/issues-emit-java.md, "conformance runner"). */

  /** The SDK type of an operation's request or response (`a2a.message.send` + Response: A2aMessageSendResponse); null when none. */
  private static Class<?> operationType(String operation, String suffix) {
    StringBuilder name = new StringBuilder("io.github.ishharness.types.");
    for (String part : operation.split("[._]")) {
      if (!part.isEmpty()) {
        name.append(Character.toUpperCase(part.charAt(0))).append(part.substring(1));
      }
    }
    try {
      return Class.forName(name.append(suffix).toString());
    } catch (ClassNotFoundException error) {
      return null;
    }
  }

  /** The typed request cannot hold the payload, found before anything is sent. Only this sends a payload as written. */
  static final class Unholdable extends IshError {
    Unholdable(String message) {
      super(message, java.util.Optional.of("decode_failed"), java.util.Map.of());
    }
  }

  /** What goes to Rust for `payload` where the typed request leaves a member of it out: the typed JSON with the members the SDK
   * fills itself, which is what the SDK's class writes; null where it holds them all (the typed call) or no request type does.
   * The request type has no member for those, so it cannot be the generated operation's argument.
   * A payload the request cannot hold (a name its type does not declare, and a value the step wants refused: `refused`) is
   * {@link Unholdable}; a declared member it loses fails the run. */
  private static JsonNode typedAndFilled(String operation, JsonNode payload, boolean refused) {
    Class<?> type = operationType(operation, "Request");
    // agent.run is the SDK's Agent (AgentRun checks what its request holds), not a request written as a whole
    if (type == null || operation.equals("agent.run")) {
      return null;
    }
    JsonNode sent = toJson(build(type, payload)); // a payload that is no object is unholdable here, as in every runner
    if (!(payload instanceof ObjectNode)) {
      return null;
    }
    Comparison found = new Comparison(operation, refused);
    found.whole(requestKind(operation), payload, sent, "");
    found.done();
    return found.filled ? sent : null;
  }

  /** The SDK's request of a payload; one it cannot read is {@link Unholdable}. */
  static <T> T build(Class<T> type, JsonNode payload) {
    try {
      return typed(type, payload);
    } catch (IshError error) {
      if ("decode_failed".equals(error.getCode())) {
        throw new Unholdable(error.getMessage());
      }
      throw error;
    }
  }

  /** The description's name of an operation's request type. */
  private static String requestKind(String operation) {
    for (JsonNode method : Api.DESCRIPTION.path("operation_methods")) {
      if (method.path("op").asText().equals(operation)) {
        return method.path("request").asText();
      }
    }
    return "";
  }

  /** Whether the request may leave `value` out of the member the description calls `field`: JSON null is no value, the SDK fills the
   * member itself (handle ids, registered handler names, objects given as such), or the member is plain (its zero or empty value is
   * not set and reads as none). */
  private static boolean omitted(JsonNode field, JsonNode value) {
    return value.isNull() || field.path("render").asText().equals("filled") || field.path("type").path("k").asText().equals("class") || field.path("type").path("of").path("k").asText().equals("class")
        || (field.path("render").asText().equals("plain") && !field.path("empty_is_a_value").asBoolean()
            && (value.equals(F.booleanNode(false)) || (value.isNumber() && value.asDouble() == 0) || value.asText("-").isEmpty()
                || (value.isContainerNode() && value.isEmpty())));
  }

  /** What comparing a payload with its typed request found. */
  static final class Comparison {
    private final String operation;
    private final boolean refused;
    /** A member the SDK fills itself was added to what is sent. */
    boolean filled;
    /** A member of the payload that the request cannot hold, so the payload goes as written; null where there is none. */
    private String asWritten;

    Comparison(String operation, boolean refused) {
      this.operation = operation;
      this.refused = refused;
    }

    void done() {
      if (asWritten != null) {
        throw new Unholdable("the typed request of " + operation + " does not hold `" + asWritten + "` as the payload has it");
      }
    }

    private AssertionError lost(String member) {
      return new AssertionError("the typed request of " + operation + " loses the declared member `" + member + "`");
    }

    /** Checks that `sent` has every member of `given`, at any depth, where it was, and adds to it the members the SDK fills itself;
     * `kind` is the description's type of them. */
    void whole(String kind, JsonNode given, JsonNode sent, String at) {
      if (given.isObject() && sent.isObject()) {
        // The rule for a required member the payload leaves out: sdks/conformance/README.md, "The typed send".
        for (JsonNode declared : fields(kind)) {
          String name = declared.path("key").asText();
          if (refused && declared.path("required").asBoolean() && !declared.path("render").asText().equals("filled")
              && sent.hasNonNull(name) && !given.hasNonNull(name)) {
            asWritten = at + "." + name;
          }
        }
        for (Iterator<String> names = given.fieldNames(); names.hasNext();) {
          String name = names.next();
          JsonNode field = F.objectNode();
          for (JsonNode declared : fields(kind)) {
            if (declared.path("key").asText().equals(name)) {
              field = declared;
            }
          }
          String of = field.path("type").path("name").asText(field.path("type").path("of").path("name").asText());
          if (sent.has(name)) {
            whole(of, given.get(name), sent.get(name), at + "." + name);
          } else if (filled(field)) {
            ((ObjectNode) sent).set(name, given.get(name).deepCopy());
            filled = true;
          } else if (omitted(field, given.get(name))) {
            if (refused) {
              asWritten = at + "." + name;
            }
          } else if (field.isEmpty() && Api.DESCRIPTION.path("types").has(kind)) {
            asWritten = at + "." + name;
          } else {
            throw lost(at + "." + name);
          }
        }
      } else if (given.isArray() && sent.isArray()) {
        if (given.size() != sent.size()) {
          throw lost(at);
        }
        for (int index = 0; index < given.size(); index++) {
          whole(kind, given.get(index), sent.get(index), at + "[" + index + "]");
        }
      }
    }
  }

  /** The members a type declares; those of a union are its variants'. */
  private static java.util.List<JsonNode> fields(String kind) {
    JsonNode type = Api.DESCRIPTION.path("types").path(kind);
    java.util.List<JsonNode> out = new java.util.ArrayList<>();
    type.path("fields").forEach(out::add);
    type.path("variants").forEach(variant -> out.addAll(fields(variant.asText())));
    return out;
  }

  /** The three outcomes a step depends on, checked at every start of the runner. */
  static void selfCheck() {
    try {
      typedAndFilled("abi.validate", MAPPER.readTree("{\"operation\":\"x\",\"no_such_member\":1}"), false);
      throw new AssertionError("the typed send: a payload the request cannot hold is not unholdable");
    } catch (Unholdable expected) {
      // as written
    } catch (com.fasterxml.jackson.core.JsonProcessingException error) {
      throw new java.io.UncheckedIOException(error);
    }
    try {
      typedAndFilled("abi.validate", F.textNode("x"), false);
      throw new AssertionError("the typed send: a payload that is no object is not unholdable");
    } catch (Unholdable expected) {
      // as written
    }
    try {
      AgentRun.run(F.objectNode().put("user_prompt", "x").put("memory_handle", true), new AgentHandlers(), null);
      throw new AssertionError("the typed send: a run request that cannot be built is not unholdable");
    } catch (InvokeError expected) {
      if (!expected.unholdable) {
        throw new AssertionError("the typed send: a run request that cannot be built is not unholdable", expected);
      }
    }
    fails("a lost member does not fail the run",
        () -> new Comparison("abi.validate", true).whole("AbiValidateRequest", F.objectNode().put("operation", "x"), F.objectNode(), ""));
    fails("an unreadable answer does not fail the run",
        () -> answered("abi.validate", data -> typed(operationType("abi.validate", "Response"), data), F.booleanNode(true)));
  }

  private static void fails(String what, Runnable act) {
    try {
      act.run();
    } catch (AssertionError expected) {
      return;
    }
    throw new AssertionError("the typed send: " + what);
  }

  private static boolean filled(JsonNode field) {
    return field.path("render").asText().equals("filled") || field.path("type").path("k").asText().equals("class") || field.path("type").path("of").path("k").asText().equals("class");
  }

  /** sdks/generator/describe/api.json, beside the filled members data the run names. */
  private static final class Api {
    static final JsonNode DESCRIPTION = read();

    private static JsonNode read() {
      try {
        return MAPPER.readTree(java.nio.file.Path.of(System.getenv("ISH_CONFORMANCE_FILLED_MEMBERS")).toAbsolutePath().getParent()
            .resolveSibling("generator/describe/api.json").toFile());
      } catch (java.io.IOException error) {
        throw new java.io.UncheckedIOException(error);
      }
    }
  }

  /** The typed call of one operation: the payload becomes the SDK's request type, the typed response comes back as JSON. */
  public static JsonNode call(String operation, JsonNode payload) {
    return call(operation, payload, false);
  }

  /** {@code call} for an operation step of a case: `refused` says that the step wants an error. */
  private static JsonNode call(String operation, JsonNode payload, boolean refused) {
    if (operation.equals("workflow.graph.validate") && payload instanceof ObjectNode given && given.path("graph").isObject()) {
      // A graph given as its JSON definition: Rust validates a graph by its handle, so it is built first.
      ObjectNode request = given.deepCopy();
      String built = withGraphHandle(request, "handle");
      try {
        return call(operation, request, refused);
      } finally {
        closeBuilt(built);
      }
    }
    JsonNode written = typedAndFilled(operation, payload, refused);
    if (written != null) {
      return checked(operation, operationType(operation, "Response"), Raw.nativeCall(operation, written));
    }
    Optional<JsonNode> answer = Dispatch.call(operation, payload);
    if (answer.isPresent()) {
      return answer.get();
    }
    if (operation.equals("agent.run")) {
      return runAgent(payload, new AgentHandlers(), null);
    }
    if (ENTRY_ONLY.containsKey(operation)) {
      // an entry-only operation with no host handler given: the payload (its handle and registered_handlers included) goes to Rust unchanged
      ObjectNode body = F.objectNode();
      body.put("operation", operation);
      body.set("payload", payload);
      return checked(operation, ENTRY_ONLY.get(operation), Raw.run(Raw.CALL_WITH_HANDLERS, body, Map.of(), null, null, false, 0));
    }
    throw new IllegalStateException("the typed SDK has no method for the operation " + operation + "; change the case to use the public SDK path");
  }

  /** An entry-only operation with host handlers: `registered_handlers` names them; the typed response as JSON. */
  public static JsonNode entryCall(String operation, JsonNode payload, Map<String, ? extends Raw.Handler> handlers, Cancellation cancel) {
    JsonNode data = Raw.runHandlers(operation, payload, handlers, cancel);
    Class<?> type = ENTRY_ONLY.get(operation);
    return checked(operation, type, data);
  }

  /** Rust's answer as the response type reads it. One it cannot read fails the run: no expected error answers for it. */
  public static <T> T answered(String operation, java.util.function.Function<JsonNode, T> decoder, JsonNode data) {
    try {
      return decoder.apply(data);
    } catch (RuntimeException error) {
      throw new AssertionError("the response type of " + operation + " cannot read the answer: " + error.getMessage(), error);
    }
  }

  /** Rust's answer as the SDK's response type reads and writes it; one it cannot read fails the run. */
  private static JsonNode checked(String operation, Class<?> type, JsonNode data) {
    return type == null ? data : toJson(answered(operation, answer -> typed(type, answer), data));
  }

  /** A call whose SDK error is an InvokeError. */
  /** One operation as the wire has it: the payload goes to Rust as written, below the typed request (a step with `raw: true`). */
  public static JsonNode invokeRaw(String operation, JsonNode payload) {
    try {
      return Raw.nativeCall(operation, payload);
    } catch (IshError error) {
      throw InvokeError.from(error);
    }
  }

  public static JsonNode invoke(String operation, JsonNode payload) {
    return invoke(operation, payload, false);
  }

  static JsonNode invoke(String operation, JsonNode payload, boolean refused) {
    try {
      return call(operation, payload, refused);
    } catch (IshError error) {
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
    } catch (IshError error) {
      out.put("ok", false);
      out.put("error", error.getMessage());
      out.put("code", error.getCode());
      JsonNode details = detailsNode(error);
      if (!details.isEmpty()) {
        out.set("details", details);
      }
    }
    return out;
  }

  /** The envelope of one typed operation call. */
  public static ObjectNode callEnvelope(String operation, JsonNode payload) {
    return envelope(() -> call(operation, payload));
  }

  /** The agent request of a JSON payload: a JSON object (an IshError otherwise). It is not decoded as `AgentRunRequest`: that
   * type is the public per-run options (Tool values), not the wire descriptors the cases send, so Rust alone checks the members. */
  public static ObjectNode agentRequest(JsonNode request) {
    if (request instanceof ObjectNode object) {
      return object;
    }
    throw new IshError("agent request must be a JSON object", java.util.Optional.of("invalid_argument"), java.util.Map.of(), null);
  }

  /** A runner-built agent request in the 0.2.0 definition member names (Rust refuses the 0.1 names): `agent_name` is `name`,
   * `system_prompt` is `instructions`, and a model configuration object is `model_config` (`model` is a string). The case's own
   * payloads (operation_sequence steps) are never rewritten. */
  public static JsonNode definition(JsonNode request) {
    if (!(request instanceof ObjectNode given)) {
      return request;
    }
    ObjectNode copy = given.deepCopy();
    rename(copy, "agent_name", "name");
    rename(copy, "system_prompt", "instructions");
    JsonNode model = copy.get("model");
    if (model != null && model.isObject() && !copy.has("model_config")) {
      copy.remove("model");
      copy.set("model_config", model);
    }
    return copy;
  }

  private static void rename(ObjectNode request, String from, String to) {
    if (request.has(from) && !request.has(to)) {
      request.set(to, request.remove(from));
    }
  }

  /** One agent run with the handlers given; the typed response as JSON. */
  public static JsonNode runAgent(JsonNode request, AgentHandlers handlers, Cancellation cancel) {
    return checked("agent.run", AgentRunResponse.class, Raw.runAgent(agentRequest(request), handlers, cancel));
  }

  /** One agent run in the async form (Rust serves an asynchronous call's handlers concurrently, a blocking call's one at a time). */
  public static JsonNode runAgentAsync(JsonNode request, AgentHandlers handlers, Cancellation cancel) {
    try {
      return checked("agent.run", AgentRunResponse.class, Raw.runAgentAsync(agentRequest(request), handlers, cancel).join());
    } catch (java.util.concurrent.CompletionException error) {
      throw error.getCause() instanceof RuntimeException cause ? cause : error;
    }
  }

  /** Opens one streamed agent run (the first pull starts it). */
  public static Raw.RunnerStream openStream(JsonNode request, AgentHandlers handlers, Cancellation cancel) {
    return Raw.openStream(agentRequest(request), handlers, cancel);
  }

  /** One streamed agent run: `onEvent` sees every event as it is pulled; the run's response (null node after an early stop). */
  public static JsonNode streamAgent(JsonNode request, AgentHandlers handlers, Cancellation cancel, java.util.function.Consumer<JsonNode> onEvent) {
    Raw.RunnerStream stream = openStream(request, handlers, cancel);
    IshError failure = null;
    try {
      for (Optional<StreamEvent> event = stream.next(); event.isPresent(); event = stream.next()) {
        onEvent.accept(toJson(event.get()));
      }
    } catch (IshError error) {
      failure = error;
    }
    Optional<AgentRunResponse> result = Optional.empty();
    IshError resultFailure = null;
    try {
      result = stream.result();
    } catch (IshError error) {
      resultFailure = error;
    }
    IshError closeFailure = null;
    try {
      stream.close();
    } catch (IshError error) {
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

  /** Moves the host tools and host workflows (descriptors without an `operation`) and the host subagents out of the request into
   * the handlers; the runner composes `registered_tools` and the callback order from them. */
  public static AgentHandlers hostPrimitives(ObjectNode request, AgentHandlers given, List<HostTool> tools, List<HostSubagent> subagents, ToolHandler tool, ToolHandler subagent) {
    JsonNode listed = request.get("tools");
    if (listed != null && listed.isArray()) {
      ArrayNode kept = F.arrayNode();
      for (JsonNode descriptor : listed) {
        if (descriptor.hasNonNull("operation")) {
          kept.add(descriptor);
        } else {
          tools.add(new HostTool().withDescriptor(descriptor).withHandler(tool));
        }
      }
      request.set("tools", kept);
    }
    JsonNode flows = request.get("workflows");
    List<HostWorkflow> workflows = new ArrayList<>();
    if (flows != null && flows.isArray()) {
      ArrayNode kept = F.arrayNode();
      for (JsonNode descriptor : flows) {
        if (descriptor.hasNonNull("operation")) {
          kept.add(descriptor);
        } else {
          workflows.add(new HostWorkflow().withDescriptor(descriptor).withHandler(tool));
        }
      }
      request.set("workflows", kept);
    }
    JsonNode hosted = request.remove("host_subagents");
    if (hosted != null && hosted.isArray()) {
      for (JsonNode descriptor : hosted) {
        subagents.add(new HostSubagent().withDescriptor(descriptor).withHandler(subagent));
      }
    }
    request.remove("registered_tools");
    List<Raw.HostPrimitive> allTools = new ArrayList<>(given.tools);
    allTools.addAll(tools);
    List<Raw.HostPrimitive> allFlows = new ArrayList<>(given.workflows);
    allFlows.addAll(workflows);
    List<Raw.HostPrimitive> allSubagents = new ArrayList<>(given.hostSubagents);
    allSubagents.addAll(subagents);
    return given.withTools(allTools).withWorkflows(allFlows).withHostSubagents(allSubagents);
  }

  // ---- objects over a Rust handle (what the 0.1 facades answered) ----

  /** Opens a retained session through an entry point whose handlers are a table by name. */
  public static Over openEntry(String entry, ObjectNode request, Map<String, ? extends Raw.Handler> handlers, String closed, String prefix) {
    Raw.Opened opened = Raw.open(entry, request, Map.of(), Raw.tableRoute(handlers), List.of(closed));
    String handle = opened.data().path("handle").asText(null);
    if (handle == null) {
      opened.session().release();
      throw new IshError("the open call answered no handle", java.util.Optional.of("no_handle"), java.util.Map.of(), null);
    }
    return new Over(handle, prefix, opened.data(), opened.session());
  }

  /** A fleet of asynchronous subagent jobs run by host handlers; the handlers' names are the request's subagents. */
  public static Over openAsyncFleet(JsonNode request, Map<String, ToolHandler> handlers) {
    ObjectNode body = request == null || !request.isObject() ? F.objectNode() : ((ObjectNode) request).deepCopy();
    ArrayNode names = body.putArray("subagents");
    handlers.keySet().forEach(names::add);
    return openEntry("ish_ffi_async_jobs_open_fleet_completion", body, handlers, "__ish_fleet_closed", "async_fleet");
  }

  /** The agent HTTP server: Rust owns the socket, the host serves the routes; the handlers' names are the request's handlers. */
  public static Over openHttpServer(JsonNode request, Map<String, ToolHandler> handlers) {
    ObjectNode body = request == null || !request.isObject() ? F.objectNode() : ((ObjectNode) request).deepCopy();
    ArrayNode names = body.putArray("handlers");
    handlers.keySet().forEach(names::add);
    return openEntry("ish_ffi_http_server_open_completion", body, handlers, "__ish_http_server_closed", "http_server");
  }

  /** A persistence store whose records the host stores (a storage connector); `onClose` answers the connector's close request. */
  public static Over openPersistenceConnector(JsonNode request, StorageHandler storage, Runnable onClose) {
    Raw.Route close = (name, arguments, cancel, id) -> {
      if (onClose != null) {
        onClose.run();
      }
      return com.fasterxml.jackson.databind.node.NullNode.getInstance();
    };
    Raw.Session session = new Raw.Session(Map.of("__ish_storage", storage.route(), "__ish_storage_close", close), null, true,
        List.of("__ish_storage_closed"));
    JsonNode data;
    try {
      io.github.ishharness.internal.Native lib = Raw.lib();
      data = io.github.ishharness.internal.Wire.readEnvelope(lib, lib.open("ish_ffi_persistence_open_connector_completion",
          io.github.ishharness.internal.Wire.text(request == null ? F.objectNode() : request), session.key, 0));
    } catch (IshError error) {
      session.release();
      throw error;
    }
    return new Over(data.path("handle").asText(), "persistence", data, session);
  }

  // ---- the durable workflow runs over a persistence handle ----

  private static final Map<String, Workflow> KEPT = new ConcurrentHashMap<>();

  /** The Workflow over the store of `handle` (the same object for every call; the runner closes the store itself). */
  private static Workflow keptWorkflow(String handle) {
    return KEPT.computeIfAbsent(handle, Attach::workflow);
  }

  private static BiFunction<ObjectNode, Cancellation, Object> stepOf(String name, Raw.Handler handler) {
    return (arguments, cancel) -> {
      try {
        Object value = handler.invoke(name, arguments, cancel, 0);
        return value instanceof CompletableFuture<?> future ? future.get() : value;
      } catch (RuntimeException error) {
        throw error;
      } catch (Exception error) {
        throw new RuntimeException(error);
      }
    };
  }

  /** The graph of a spec (entry, nodes, edges, conditional and parallel edges, reducers) built through the Graph class; the
   * handlers serve the nodes by handler name, the fallback (when given) every node of its own. */
  public static Graph graphOf(JsonNode spec, Function<String, Raw.Handler> handlers, boolean fallback) {
    GraphOptions given = new GraphOptions();
    if (spec.hasNonNull("entry")) {
      given.withEntry(spec.get("entry").asText());
    }
    if (spec.hasNonNull("max_steps")) {
      given.withMaxSteps(spec.get("max_steps").asLong());
    }
    if (spec.path("compensate_on_failure").asBoolean(false)) {
      given.withCompensateOnFailure(true);
    }
    Graph graph = new Graph(given);
    try {
      for (JsonNode node : spec.path("nodes")) {
        ObjectNode flat = node.isObject() ? ((ObjectNode) node).deepCopy() : F.objectNode();
        JsonNode id = flat.has("id") ? flat.remove("id") : flat.remove("name");
        String name = id == null ? "" : id.asText();
        String key = flat.hasNonNull("handler") ? flat.get("handler").asText() : name;
        flat.remove("name");
        if (fallback) {
          flat.put("name", name);
          flat.put("handle", io.github.ishharness.internal.Handled.id(graph));
          call("workflow.graph.add_node", flat);
        } else {
          Raw.Handler handler = handlers.apply(key);
          graph.addNode(name, handler == null ? (arguments, cancel) -> { throw hostError("no handler " + key); } : stepOf(key, handler),
              typed(WorkflowGraphAddNodeRequest.class, flat));
        }
      }
      for (Iterator<Map.Entry<String, JsonNode>> it = spec.path("edges").fields(); it.hasNext();) {
        Map.Entry<String, JsonNode> edge = it.next();
        for (JsonNode target : edge.getValue()) {
          graph.addEdge(edge.getKey(), target.asText());
        }
      }
      for (Iterator<Map.Entry<String, JsonNode>> it = spec.path("conditional_edges").fields(); it.hasNext();) {
        Map.Entry<String, JsonNode> edge = it.next();
        List<ConditionalBranch> branches = new ArrayList<>();
        for (JsonNode branch : edge.getValue().path("branches")) {
          branches.add(typed(ConditionalBranch.class, branch));
        }
        graph.addBranch(edge.getKey(), branches, edge.getValue().path("default").asText(""));
      }
      for (Iterator<Map.Entry<String, JsonNode>> it = spec.path("parallel_edges").fields(); it.hasNext();) {
        Map.Entry<String, JsonNode> edge = it.next();
        List<String> targets = new ArrayList<>();
        edge.getValue().forEach(target -> targets.add(target.asText()));
        graph.addParallel(edge.getKey(), targets);
      }
      for (Iterator<Map.Entry<String, JsonNode>> it = spec.path("reducers").fields(); it.hasNext();) {
        Map.Entry<String, JsonNode> reducer = it.next();
        graph.setReducer(reducer.getKey(), typed(StateReducer.class, reducer.getValue()));
      }
    } catch (RuntimeException error) {
      graph.close();
      throw error;
    }
    return graph;
  }

  /** The options of a graph run: the request without its graph, initial state and handle, typed. */
  private static WorkflowGraphRunRequest runOptions(JsonNode request, Raw.Handler fallback, Cancellation cancel) {
    ObjectNode rest = request.deepCopy();
    rest.remove("graph");
    rest.remove("initial_state");
    rest.remove("handle");
    WorkflowGraphRunRequest options = typed(WorkflowGraphRunRequest.class, rest);
    if (fallback != null) {
      options.withFallback(stepOf("", fallback));
    }
    if (cancel != null) {
      options.withCancellation(cancel);
    }
    return options;
  }

  private static Object initialStateOf(JsonNode request) {
    return request.has("initial_state") ? request.get("initial_state") : F.nullNode();
  }

  /** `Workflow.runGraph` of `request` over the store `handle` with host step handlers (by name) and an optional fallback
   * handler; the typed response as JSON. */
  public static JsonNode runGraph(String handle, JsonNode request, Map<String, ? extends Raw.Handler> handlers, Raw.Handler fallback, Cancellation cancel) {
    if (asynchronous(handlers, fallback)) {
      // The public function members take blocking functions only: an asynchronous handler goes through the raw entry point, where Rust refuses it in a blocking call.
      return runGraphRaw(handle, request, handlers, fallback, cancel);
    }
    try (Graph graph = graphOf(request.path("graph"), handlers::get, fallback != null)) {
      WorkflowGraphRunRequest options = runOptions(request, fallback, cancel);
      return toJson(keptWorkflow(handle).runGraph(graph, initialStateOf(request), options));
    }
  }

  /** A graph run with host step handlers (by name) and an optional fallback handler; the typed response as JSON. A graph the case
   * gives as a JSON definition (`graph`) is built first through the graph builder operations: Rust runs a graph by its handle. */
  static JsonNode runGraphRaw(String handle, JsonNode request, Map<String, ? extends Raw.Handler> handlers, Raw.Handler fallback, Cancellation cancel) {
    ObjectNode own = ((ObjectNode) request).deepCopy();
    Graph built = rawGraph(own);
    ObjectNode payload = graphPayload(handle, own, handlers, fallback);
    try {
      JsonNode data = Raw.run("ish_ffi_workflow_graph_run_completion", payload, Raw.routesOf(handlers), fallback == null ? null : fallback.route(), cancel, false, 0);
      return toJson(typed(WorkflowGraphRunResponse.class, data));
    } finally {
      built.close();
    }
  }

  /** The graph of the payload's JSON definition built through the Graph class (its nodes are added without a function: the
   * handlers run through the raw entry point), its handle put in place of the definition. */
  private static Graph rawGraph(ObjectNode payload) {
    Graph graph = graphOf(payload.path("graph"), key -> null, true);
    payload.remove("graph");
    payload.put("graph_handle", io.github.ishharness.internal.Handled.id(graph));
    return graph;
  }

  /** The async form of `runGraph` (its handlers may run concurrently). */
  static CompletableFuture<JsonNode> runGraphAsyncRaw(String handle, JsonNode request, Map<String, ? extends Raw.Handler> handlers, Raw.Handler fallback, Cancellation cancel) {
    ObjectNode own = ((ObjectNode) request).deepCopy();
    Graph built = rawGraph(own);
    ObjectNode payload = graphPayload(handle, own, handlers, fallback);
    CompletableFuture<JsonNode> run = Raw.runAsync("ish_ffi_workflow_graph_run_completion", payload, Raw.routesOf(handlers), fallback == null ? null : fallback.route(), cancel, 0);
    run.whenComplete((value, error) -> built.close());
    CompletableFuture<JsonNode> decoded = run.thenApply(data -> toJson(typed(WorkflowGraphRunResponse.class, data)));
    // Cancelling the returned future cancels the run itself (its cancel-forwarding future).
    decoded.whenComplete((value, error) -> {
      if (decoded.isCancelled()) {
        run.cancel(true);
      }
    });
    return decoded;
  }

  /** The JSON answer of an asynchronous run; the graph is released when it ends and cancelling the answer cancels the run itself. */
  private static CompletableFuture<JsonNode> dependent(CompletableFuture<WorkflowGraphRunResponse> source, Graph graph) {
    source.whenComplete((value, error) -> graph.close());
    CompletableFuture<JsonNode> decoded = source.thenApply(Host::toJson);
    decoded.whenComplete((value, error) -> {
      if (decoded.isCancelled()) {
        source.cancel(true);
      }
    });
    return decoded;
  }

  private static boolean asynchronous(Map<String, ? extends Raw.Handler> handlers, Raw.Handler fallback) {
    return (fallback != null && fallback.asynchronous) || handlers.values().stream().anyMatch(handler -> handler.asynchronous);
  }

  /** `Workflow.runGraph` with one host step that serves every node by its handler name (the Steps form of the Rust runner). */
  public static JsonNode runGraphSteps(String handle, JsonNode request, Raw.Handler step, Cancellation cancel) {
    try (Graph graph = graphOf(request.path("graph"), key -> step, false)) {
      return toJson(keptWorkflow(handle).runGraph(graph, initialStateOf(request), runOptions(request, null, cancel)));
    }
  }

  /** The async form of `runGraphSteps`. */
  public static CompletableFuture<JsonNode> runGraphStepsAsync(String handle, JsonNode request, Raw.Handler step, Cancellation cancel) {
    Graph graph = graphOf(request.path("graph"), key -> step, false);
    CompletableFuture<WorkflowGraphRunResponse> source;
    try {
      source = keptWorkflow(handle).runGraphAsync(graph, initialStateOf(request), runOptions(request, null, cancel));
    } catch (RuntimeException error) {
      graph.close();
      throw error;
    }
    return dependent(source, graph);
  }

  /** The async form of `runGraph` (its handlers may run concurrently). */
  public static CompletableFuture<JsonNode> runGraphAsync(String handle, JsonNode request, Map<String, ? extends Raw.Handler> handlers, Raw.Handler fallback, Cancellation cancel) {
    if (asynchronous(handlers, fallback)) {
      return runGraphAsyncRaw(handle, request, handlers, fallback, cancel);
    }
    Graph graph = graphOf(request.path("graph"), handlers::get, fallback != null);
    CompletableFuture<WorkflowGraphRunResponse> source;
    try {
      source = keptWorkflow(handle).runGraphAsync(graph, initialStateOf(request), runOptions(request, fallback, cancel));
    } catch (RuntimeException error) {
      graph.close();
      throw error;
    }
    return dependent(source, graph);
  }

  private static ObjectNode graphPayload(String handle, JsonNode request, Map<String, ? extends Raw.Handler> handlers, Raw.Handler fallback) {
    ObjectNode payload = Raw.layered(request, F.objectNode().put("handle", handle));
    if (fallback == null) {
      payload = Raw.withMember(payload, "registered_handlers", Raw.registered(null, handlers));
    }
    return payload;
  }

  /** Replaces a JSON `graph` of the payload by the handle (under `member`) of the same graph built through the builder operations;
   * the built handle (null when the payload named no graph). */
  public static String withGraphHandle(ObjectNode payload, String member) {
    JsonNode graph = payload.get("graph");
    if (graph == null || !graph.isObject()) {
      return null;
    }
    String built = buildGraph(graph);
    payload.remove("graph");
    payload.put(member, built);
    return built;
  }

  private static void closeBuilt(String handle) {
    if (handle != null) {
      try {
        Raw.closeHandle(handle);
      } catch (IshError ignored) {
        // a graph handle the run already released
      }
    }
  }

  /** The handle of a graph built from its JSON definition through workflow.graph.create, add_node, add_edge, add_parallel,
   * add_conditional and set_reducer (each through the SDK's typed operation layer). */
  public static String buildGraph(JsonNode graph) {
    ObjectNode create = F.objectNode();
    for (String member : List.of("entry", "max_steps", "compensate_on_failure")) {
      if (graph.hasNonNull(member)) {
        create.set(member, graph.get(member));
      }
    }
    String handle = call("workflow.graph.create", create).path("handle").asText();
    try {
      for (JsonNode node : graph.path("nodes")) {
        ObjectNode add = node.isObject() ? ((ObjectNode) node).deepCopy() : F.objectNode();
        if (add.has("id")) {
          add.set("name", add.remove("id"));
        }
        add.put("handle", handle);
        call("workflow.graph.add_node", add);
      }
      for (Iterator<Map.Entry<String, JsonNode>> it = graph.path("edges").fields(); it.hasNext();) {
        Map.Entry<String, JsonNode> edge = it.next();
        for (JsonNode target : edge.getValue()) {
          call("workflow.graph.add_edge", F.objectNode().put("handle", handle).put("source", edge.getKey()).put("target", target.asText()));
        }
      }
      for (Iterator<Map.Entry<String, JsonNode>> it = graph.path("parallel_edges").fields(); it.hasNext();) {
        Map.Entry<String, JsonNode> edge = it.next();
        ObjectNode add = F.objectNode().put("handle", handle).put("source", edge.getKey());
        add.set("targets", edge.getValue());
        call("workflow.graph.add_parallel", add);
      }
      for (Iterator<Map.Entry<String, JsonNode>> it = graph.path("conditional_edges").fields(); it.hasNext();) {
        Map.Entry<String, JsonNode> edge = it.next();
        ObjectNode add = F.objectNode().put("handle", handle).put("source", edge.getKey());
        add.set("branches", edge.getValue().path("branches"));
        add.set("default", edge.getValue().path("default"));
        call("workflow.graph.add_conditional", add);
      }
      for (Iterator<Map.Entry<String, JsonNode>> it = graph.path("reducers").fields(); it.hasNext();) {
        Map.Entry<String, JsonNode> reducer = it.next();
        ObjectNode add = F.objectNode().put("handle", handle).put("field", reducer.getKey());
        add.set("reducer", reducer.getValue());
        call("workflow.graph.set_reducer", add);
      }
    } catch (RuntimeException error) {
      closeBuilt(handle);
      throw error;
    }
    return handle;
  }

  /** `Workflow.runStep` of `request` (step_name, step_key and the request members) over the store `handle`; the typed response as JSON. */
  public static JsonNode runHostStep(String handle, JsonNode request, Raw.Handler handler, Cancellation cancel) {
    ObjectNode rest = request.deepCopy();
    String name = rest.path("step_name").asText("");
    String key = rest.path("step_key").asText("");
    rest.remove("handle");
    rest.remove("step_name");
    rest.remove("step_key");
    WorkflowCallbackStepRunRequest options = typed(WorkflowCallbackStepRunRequest.class, rest);
    if (cancel != null) {
      options.withCancellation(cancel);
    }
    return toJson(keptWorkflow(handle).runStep(name, key, stepOf(name, handler), options));
  }

  /** A transactional side effect over a persistence handle: the tool's handler, and the reserved status lookup when given. */
  public static JsonNode sideEffectExecute(String handle, JsonNode request, Raw.Handler handler, Raw.Handler statusLookup, Cancellation cancel) {
    ObjectNode payload = Raw.layered(request, F.objectNode().put("handle", handle));
    Map<String, Raw.Handler> reserved = new LinkedHashMap<>();
    reserved.put("__ish_status_lookup", statusLookup);
    String tool = payload.path("tool_name").isTextual() ? payload.path("tool_name").asText() : null;
    payload = Raw.withMember(payload, "registered_handlers", Raw.registered(tool, reserved));
    return Raw.run("ish_ffi_transactional_side_effect_run_completion", payload, Raw.routesOf(reserved), handler.route(), cancel, false, 0);
  }

  /** A data policy engine operation (check, sanitize, unmask) with the host engine, when given, under the name `policy_engine`. */
  public static JsonNode policyEngineCall(String handle, String operation, JsonNode request, Raw.Handler engine, Cancellation cancel) {
    ObjectNode payload = Raw.layered(request, F.objectNode().put("handle", handle));
    Map<String, Raw.Handler> reserved = new LinkedHashMap<>();
    reserved.put("policy_engine", engine);
    Class<?> type = switch (operation) {
      case "data_policy.engine.check" -> DataPolicyEngineCheckResponse.class;
      case "data_policy.engine.sanitize" -> DataPolicyEngineSanitizeResponse.class;
      default -> DataPolicyEngineUnmaskResponse.class;
    };
    return toJson(typed(type, Raw.runHandlers(operation, payload, reserved, cancel)));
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

    /** The storage function of `Persistence.connect`: one StorageRequest in, the answer out. */
    public Function<StorageRequest, Object> storage() {
      return request -> serve(toJson(request));
    }

    /** The storage handler: one StorageRequest in, the answer out. */
    public StorageHandler handler() {
      return StorageHandler.blocking((request, cancel) -> serve(request));
    }

    public JsonNode serve(JsonNode request) {
      // the typed request keeps the members its type does not name in a record; the store keeps plain rows
      request = io.github.ishharness.internal.Wire.folded(request);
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
          throw new IshError("unsupported storage operation " + operation, java.util.Optional.of("host_callback_failed"), java.util.Map.of(), null);
      }
    }
  }
}
