package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.concurrent.CompletionStage;
import java.util.concurrent.ConcurrentHashMap;
import java.util.function.Function;

/** Rust-backed A2A history and ACP session protocols with Java host callbacks. */
public final class AgentProtocols {
  private AgentProtocols() {}

  private static final ObjectMapper JSON = new ObjectMapper();

  /** Routes A2A messages to registered host callbacks and stores bounded history in Rust. */
  public static final class A2ARouter implements AutoCloseable {
    private final IshClient client;
    private final String handle;
    private final Map<String, Function<JsonNode, CompletionStage<JsonNode>>> endpoints =
        new ConcurrentHashMap<>();
    private boolean closed;

        /**
     * Creates a router with the Rust runtime's default history limits.
     *
     * @param client the shared runtime client
     */
    public A2ARouter(IshClient client) {
      this(client, null, null);
    }

        /**
     * Creates a router with an optional message-count history limit.
     *
     * @param client the shared runtime client
     * @param maxMessages the optional history message limit
     */
    public A2ARouter(IshClient client, Integer maxMessages) {
      this(client, maxMessages, null);
    }

        /**
     * Creates a router with optional message-count and byte-count history limits.
     *
     * @param client the shared runtime client
     * @param maxMessages the optional history message limit
     * @param maxBytes the optional history byte limit
     */
    public A2ARouter(IshClient client, Integer maxMessages, Long maxBytes) {
      this.client = Objects.requireNonNull(client, "client");
      Map<String, Object> options = new LinkedHashMap<>();
      if (maxMessages != null) options.put("max_messages", maxMessages);
      if (maxBytes != null) options.put("max_bytes", maxBytes);
      this.handle = invoke("a2a.create", options).path("handle").asText();
    }

        /**
     * Registers the callback invoked for messages addressed to {@code name}.
     *
     * @param name the stable endpoint name
     * @param handler the callback invoked for matching requests
     */
    public void registerEndpoint(
        String name, Function<JsonNode, CompletionStage<JsonNode>> handler) {
      Objects.requireNonNull(handler, "handler");
      Map<String, Object> args = new LinkedHashMap<>();
      args.put("handle", handle);
      args.put("name", name);
      invoke("a2a.endpoint.register", args);
      endpoints.put(name, handler);
    }

    public boolean unregisterEndpoint(String name) {
      JsonNode result = invoke("a2a.endpoint.unregister", Map.of("handle", handle, "name", name));
      endpoints.remove(name);
      return result.path("removed").asBoolean();
    }

        /**
     * Creates a validated A2A message and assigns a correlation identifier when omitted.
     *
     * @param sender the message sender identifier
     * @param recipient the recipient identifier
     * @param action the action name
     * @param payload the message payload
     * @param correlationId the optional correlation identifier
     * @return the validated message object
     */
    public JsonNode createMessage(
        String sender, String recipient, String action, Object payload, String correlationId) {
      Map<String, Object> args = new LinkedHashMap<>();
      args.put("handle", handle);
      args.put("sender", sender);
      args.put("recipient", recipient);
      args.put("action", action);
      args.put("payload", payload);
      if (correlationId != null) args.put("correlation_id", correlationId);
      return invoke("a2a.message.create", args).path("message").deepCopy();
    }

    public boolean appendMessage(JsonNode message) {
      return invoke("a2a.message.append", Map.of("handle", handle, "message", message))
          .path("appended").asBoolean();
    }

        /**
     * Appends a message to bounded history, then invokes the registered recipient callback.
     *
     * @param message the message to send
     * @return a future containing the recipient callback result
     */
    public java.util.concurrent.CompletableFuture<JsonNode> send(JsonNode message) {
      String recipient = message.path("recipient").asText();
      var handler = endpoints.get(recipient);
      JsonNode route = invoke("a2a.message.route", Map.of("handle", handle, "message", message));
      if (!"dispatched".equals(route.path("status").asText()))
        return java.util.concurrent.CompletableFuture.completedFuture(route.deepCopy());
      if (handler == null)
        return java.util.concurrent.CompletableFuture.failedFuture(
            new IllegalStateException("Rust dispatched an A2A message without a registered host callback"));
      return handler.apply(message).toCompletableFuture();
    }

        /**
     * Creates and sends one message, returning the recipient callback's result.
     *
     * @param sender the message sender identifier
         * @param recipient recipient identifier
         * @param action A2A action name
         * @param payload message payload
         * @return a future containing the recipient callback result
     */
    public java.util.concurrent.CompletableFuture<JsonNode> request(
        String sender, String recipient, String action, Object payload) {
      return send(createMessage(sender, recipient, action, payload, null));
    }

    /**
     * Returns a snapshot of stored messages, optionally filtered and limited.
     *
     * @param correlationId optional correlation identifier
     * @param limit maximum messages to return
     * @return an immutable snapshot of the stored messages
     */
    public List<JsonNode> history(String correlationId, Integer limit) {
      Map<String, Object> args = new LinkedHashMap<>();
      args.put("handle", handle);
      if (correlationId != null) args.put("correlation_id", correlationId);
      if (limit != null) args.put("limit", limit);
      List<JsonNode> result = new ArrayList<>();
      invoke("a2a.history", args).path("messages").forEach(item -> result.add(item.deepCopy()));
      return List.copyOf(result);
    }

    /** Removes all messages from this router's history. */
    public void clear() {
      invoke("a2a.clear", Map.of("handle", handle));
    }

    @Override
    public void close() {
      if (closed) return;
      invoke("handle.close", Map.of("handle", handle));
      endpoints.clear();
      closed = true;
    }

    private JsonNode invoke(String operation, Object args) {
      return client.invoke(operation, JSON.valueToTree(args));
    }


  }

  /** Handles ACP JSON-RPC messages and delegates agent prompts to a host callback. */
  public static final class ACPServer implements AutoCloseable {
    private final IshClient client;
    private final String handle;
    private final Function<String, CompletionStage<String>> runAgent;
    private boolean closed;

    /**
     * Creates an ACP handler with an asynchronous agent callback.
     *
     * @param client shared runtime client
     * @param runAgent agent callback
     */
    public ACPServer(IshClient client, Function<String, CompletionStage<String>> runAgent) {
      this.client = Objects.requireNonNull(client, "client");
      this.runAgent = Objects.requireNonNull(runAgent, "runAgent");
      this.handle = client.invoke("acp.create", JSON.createObjectNode()).path("handle").asText();
    }

    /**
     * Validates and handles one ACP JSON-RPC line, calling the agent when needed.
     *
     * @param line ACP request line
     * @return a stage containing the JSON-RPC response
     */
    public CompletionStage<JsonNode> handleMessage(String line) {
      JsonNode dispatch =
          client.invoke(
              "acp.handle_rpc", JSON.valueToTree(Map.of("handle", handle, "request", line)));
      if (!dispatch.path("needs_agent_prompt").asBoolean())
        return java.util.concurrent.CompletableFuture.completedFuture(
            dispatch.path("response").deepCopy());
      String prompt = dispatch.path("prompt").asText();
      return runAgent
          .apply(prompt)
          .thenApply(answer -> client.invoke("acp.complete_turn", JSON.valueToTree(Map.of(
              "id", dispatch.path("id"), "response", answer, "session_id", dispatch.path("session_id")))));
    }

    /**
     * Returns the stored status for a session, or {@code null} if it has no status.
     *
     * @param sessionId session identifier
     * @return the stored session status, or null when unavailable
     */
    public String sessionStatus(String sessionId) {
      JsonNode status =
          client
              .invoke(
                  "acp.session_status",
                  JSON.valueToTree(Map.of("handle", handle, "session_id", sessionId)))
              .get("status");
      return status == null || status.isNull() ? null : status.asText();
    }

    @Override
    public void close() {
      if (closed) return;
      client.invoke("handle.close", JSON.valueToTree(Map.of("handle", handle)));
      closed = true;
    }


  }
}
