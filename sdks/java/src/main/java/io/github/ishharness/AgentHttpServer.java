package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import com.sun.net.httpserver.HttpExchange;
import com.sun.net.httpserver.HttpServer;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.Objects;
import java.util.Map;
import java.util.LinkedHashMap;
import java.util.concurrent.Executor;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;

/** HTTP transport adapter. Rust owns bind/auth/body policy and route planning. */
public final class AgentHttpServer implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final HttpServerPolicy policy;
  private final HttpAgentAdapter agent;
  private final String authToken;
  private final long maxBodyBytes;
  private final long requestTimeoutMillis;
  private final HttpServer server;
  private final ServerSocket listener;
  private volatile String webhookUrl;
  private volatile String publicBaseUrl;
  private volatile Double webhookTimeoutSeconds;
  private final ExecutorService proxyWorkers =
      Executors.newCachedThreadPool(
          task -> {
            Thread thread = new Thread(task, "ish-http-connection-proxy");
            thread.setDaemon(true);
            return thread;
          });
  private volatile boolean started;
  private final ScheduledExecutorService requestTimeouts =
      Executors.newSingleThreadScheduledExecutor(
          task -> {
            Thread thread = new Thread(task, "ish-http-request-timeouts");
            thread.setDaemon(true);
            return thread;
          });

    /**
   * Creates a server with the default 15-second request-body timeout.
   *
   * @param client the shared runtime client
   * @param agent the HTTP agent adapter
   * @param host the bind address
   * @param port the listener port
   * @param authToken the optional bearer token
   * @param maxBodyBytes the maximum accepted request-body size
   * @param executor the optional request executor
   * @throws java.io.IOException if a socket or HTTP listener cannot be created
   */
  public AgentHttpServer(
      IshClient client,
      HttpAgentAdapter agent,
      String host,
      int port,
      String authToken,
      long maxBodyBytes,
      Executor executor)
      throws IOException {
    this(client, agent, host, port, authToken, maxBodyBytes, executor, null);
  }

    /**
   * Creates a server with explicit routing, body-size, executor, and timeout settings.
   *
   * @param client the shared runtime client
   * @param agent the HTTP agent adapter
   * @param host the bind address
   * @param port the listener port
   * @param authToken the optional bearer token
   * @param maxBodyBytes the maximum accepted request-body size
   * @param executor the optional request executor
   * @param requestTimeout the maximum request-body wait time
   * @throws java.io.IOException if a socket or HTTP listener cannot be created
   */
  public AgentHttpServer(
      IshClient client,
      HttpAgentAdapter agent,
      String host,
      int port,
      String authToken,
      long maxBodyBytes,
      Executor executor,
      Duration requestTimeout)
      throws IOException {
    this.client = Objects.requireNonNull(client, "client");
    this.policy = new HttpServerPolicy(this.client);
    this.agent = Objects.requireNonNull(agent, "agent");
    this.authToken = authToken;
    this.maxBodyBytes = maxBodyBytes;
    double normalizedTimeoutSeconds = policy.validateBindOptions(
        host, authToken != null, requestTimeout == null ? null
            : requestTimeout.getSeconds() + requestTimeout.getNano() / 1_000_000_000.0);
    this.requestTimeoutMillis = Math.round(normalizedTimeoutSeconds * 1000.0);
    server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    if (executor != null) server.setExecutor(executor);
    server.createContext("/", this::handle);
    listener = new ServerSocket();
    listener.setReuseAddress(true);
    listener.bind(new InetSocketAddress(host, port));
  }

    /**
   * Creates a server bound to the supplied host and port with default body limits.
   *
   * @param client the shared runtime client
   * @param agent the HTTP agent adapter
   * @param host the bind address
   * @param port the listener port
   * @throws java.io.IOException if a socket or HTTP listener cannot be created
   */
  public AgentHttpServer(IshClient client, HttpAgentAdapter agent, String host, int port)
      throws IOException {
    this(client, agent, host, port, null, defaultMaxBodyBytes(client, host), null);
  }

    /**
   * Creates a server bound to loopback port 8000 with default body limits.
   *
   * @param client the shared runtime client
   * @param agent the HTTP agent adapter
   * @throws java.io.IOException if a socket or HTTP listener cannot be created
   */
  public AgentHttpServer(IshClient client, HttpAgentAdapter agent) throws IOException {
    this(client, agent, "127.0.0.1", 8000);
  }

  /** Configure best-effort Rust-owned approval webhook delivery. */
  public void setApprovalWebhook(String url, String publicBaseUrl, double timeoutSeconds) {
    this.webhookUrl = url;
    this.publicBaseUrl = publicBaseUrl;
    this.webhookTimeoutSeconds = timeoutSeconds;
  }

  /** Starts accepting HTTP requests; repeated calls have no effect. */
  public synchronized void start() {
    if (started) return;
    server.start();
    started = true;
    Thread acceptor =
        new Thread(
            () -> {
              while (started) {
                try {
                  Socket client = listener.accept();
                  proxyWorkers.execute(() -> proxy(client));
                } catch (IOException error) {
                  if (started)
                    System.err.println("ISH Java HTTP listener failed: " + error.getMessage());
                }
              }
            },
            "ish-http-listener");
    acceptor.setDaemon(true);
    acceptor.start();
  }

    /**
   * Returns the actual port selected for this server's listener.
   *
   * @return the actual listener port
   */
  public int port() {
    return listener.getLocalPort();
  }

  /** Read the request body before forwarding so a blocked body can receive an HTTP 408. */
  private void proxy(Socket client) {
    try (client) {
      var input = client.getInputStream();
      byte[] headerBytes = readHeaders(input);
      if (headerBytes == null) return;
      String headerText = new String(headerBytes, StandardCharsets.ISO_8859_1);
      String[] lines = headerText.substring(0, headerText.length() - 4).split("\\r\\n");
      String authorization = "";
      long contentLength = 0;
      String transferEncoding = "";
      boolean chunked = false;
      boolean hasContentLength = false;
      boolean expectContinue = false;
      for (int index = 1; index < lines.length; index++) {
        int colon = lines[index].indexOf(':');
        if (colon <= 0) continue;
        String name = lines[index].substring(0, colon).trim();
        String value = lines[index].substring(colon + 1).trim();
        if (name.equalsIgnoreCase("Authorization")) authorization = value;
        if (name.equalsIgnoreCase("Content-Length")) {
          if (!hasContentLength) {
            contentLength = parseContentLength(value);
          }
          hasContentLength = true;
        }
        if (name.equalsIgnoreCase("Transfer-Encoding")) {
          transferEncoding = transferEncoding.isEmpty() ? value : transferEncoding + "," + value;
        }
        if (name.equalsIgnoreCase("Expect") && value.equalsIgnoreCase("100-continue"))
          expectContinue = true;
      }
      var validation =
          policy.validateRequest(
              authorization,
              authToken,
              contentLength,
              maxBodyBytes,
              transferEncoding,
              hasContentLength);
      if (!validation.allowed()) {
        sendRawJson(client, validation.status(), plannedError(validation.status(), validation.error()));
        return;
      }
      chunked = !transferEncoding.isBlank();
      if (expectContinue) {
        client
            .getOutputStream()
            .write("HTTP/1.1 100 Continue\r\n\r\n".getBytes(StandardCharsets.US_ASCII));
        client.getOutputStream().flush();
      }

      byte[] body;
      if (chunked) {
        client.setSoTimeout((int) requestTimeoutMillis);
        try {
          body = readChunkedBody(input, maxBodyBytes);
        } catch (java.net.SocketTimeoutException timeout) {
          sendRawOutcome(client, "timeout", null);
          return;
        }
        if (body == null) {
          sendRawOutcome(client, "request_too_large", null);
          return;
        }
      } else if (contentLength > 0) {
        client.setSoTimeout((int) requestTimeoutMillis);
        try {
          body = input.readNBytes(Math.toIntExact(contentLength));
        } catch (java.net.SocketTimeoutException timeout) {
          sendRawOutcome(client, "timeout", null);
          return;
        }
        if (body.length != contentLength) {
          sendRawOutcome(client, "timeout", null);
          return;
        }
      } else body = new byte[0];

      try (Socket upstream = new Socket("127.0.0.1", server.getAddress().getPort())) {
        upstream.setSoTimeout((int) Math.min(Integer.MAX_VALUE, requestTimeoutMillis * 4));
        var output = upstream.getOutputStream();
        for (int index = 0; index < lines.length; index++) {
          if (index > 0
              && (lines[index].regionMatches(true, 0, "Connection:", 0, 11)
                  || lines[index].regionMatches(true, 0, "Content-Length:", 0, 15)
                  || lines[index].regionMatches(true, 0, "Transfer-Encoding:", 0, 18)
                  || lines[index].regionMatches(true, 0, "Expect:", 0, 7))) continue;
          output.write((lines[index] + "\r\n").getBytes(StandardCharsets.ISO_8859_1));
        }
        output.write(
            ("Content-Length: " + body.length + "\r\nConnection: close\r\n\r\n")
                .getBytes(StandardCharsets.US_ASCII));
        output.write(body);
        output.flush();
        upstream.getInputStream().transferTo(client.getOutputStream());
      }
    } catch (java.net.SocketTimeoutException timeout) {
      try {
        sendRawOutcome(client, "timeout", null);
      } catch (IOException ignored) {
      }
    } catch (IllegalArgumentException invalid) {
      try {
        sendRawOutcome(client, "bad_request", invalid.getMessage());
      } catch (IOException ignored) {
      }
    } catch (IOException ignored) {
      // A disconnected client or stopped listener ends this request only.
    }
  }

  private static byte[] readHeaders(java.io.InputStream input) throws IOException {
    var bytes = new ByteArrayOutputStream();
    int state = 0;
    while (bytes.size() < 65_536) {
      int value = input.read();
      if (value < 0) return null;
      bytes.write(value);
      state =
          switch (state) {
            case 0 -> value == '\r' ? 1 : 0;
            case 1 -> value == '\n' ? 2 : value == '\r' ? 1 : 0;
            case 2 -> value == '\r' ? 3 : 0;
            case 3 -> value == '\n' ? 4 : 0;
            default -> state;
          };
      if (state == 4) return bytes.toByteArray();
    }
    throw new IllegalArgumentException("Request headers too large");
  }

  /** Decode chunk framing while enforcing the shared decoded-body size limit. */
  private static byte[] readChunkedBody(java.io.InputStream input, long maxBytes)
      throws IOException {
    var decoded = new ByteArrayOutputStream();
    long total = 0;
    boolean oversized = false;
    while (true) {
      String sizeLine = readAsciiLine(input);
      long size;
      try {
        size = Long.parseLong(sizeLine.split(";", 2)[0].trim(), 16);
      } catch (NumberFormatException error) {
        throw new IllegalArgumentException("Invalid chunked request body");
      }
      if (size < 0) throw new IllegalArgumentException("Invalid chunked request body");
      if (size == 0) {
        while (true) {
          String trailer = readAsciiLine(input);
          if (trailer.isEmpty()) return oversized ? null : decoded.toByteArray();
        }
      }
      total += size;
      if (total > maxBytes) oversized = true;
      if (oversized) input.skipNBytes(size);
      else {
        byte[] chunk = input.readNBytes(Math.toIntExact(size));
        if (chunk.length != size) throw new IOException("Incomplete chunked request body");
        decoded.write(chunk);
      }
      int cr = input.read();
      int lf = input.read();
      if (cr != '\r' || lf != '\n')
        throw new IllegalArgumentException("Invalid chunked request body");
    }
  }

  private static String readAsciiLine(java.io.InputStream input) throws IOException {
    var bytes = new ByteArrayOutputStream();
    int previous = -1;
    while (bytes.size() < 8192) {
      int value = input.read();
      if (value < 0) throw new IOException("Incomplete chunked request body");
      if (previous == '\r' && value == '\n') {
        byte[] line = bytes.toByteArray();
        return new String(line, 0, Math.max(0, line.length - 1), StandardCharsets.US_ASCII);
      }
      bytes.write(value);
      previous = value;
    }
    throw new IllegalArgumentException("Chunk header too large");
  }

  private void sendRawJson(Socket client, int status, JsonNode value) throws IOException {
    JsonNode encoded = responsePlan(status, value);
    byte[] body = encoded.path("body").asText().getBytes(StandardCharsets.UTF_8);
    String reason = encoded.path("reason_phrase").asText("Error");
    int plannedStatus = encoded.path("status").asInt(status);
    var output = client.getOutputStream();
    output.write(
        ("HTTP/1.1 "
                + plannedStatus
                + " "
                + reason
                + "\r\nContent-Type: " + encoded.path("content_type").asText() + "\r\n"
                + "Content-Length: "
                + body.length
                + "\r\nConnection: " + encoded.path("connection").asText() + "\r\n\r\n")
            .getBytes(StandardCharsets.US_ASCII));
    output.write(body);
    output.flush();
  }

  private void handle(HttpExchange exchange) throws IOException {
    try {
      long contentLength =
          parseContentLength(exchange.getRequestHeaders().getFirst("Content-Length"));
      HttpServerPolicy.RequestValidation validation =
          policy.validateRequest(
              exchange.getRequestHeaders().getFirst("Authorization") == null
                  ? ""
                  : exchange.getRequestHeaders().getFirst("Authorization"),
              authToken,
              contentLength,
              maxBodyBytes,
              exchange.getRequestHeaders().getFirst("Transfer-Encoding") == null
                  ? ""
                  : exchange.getRequestHeaders().getFirst("Transfer-Encoding"),
              exchange.getRequestHeaders().containsKey("Content-Length"));
      if (!validation.allowed()) {
        sendJson(exchange, validation.status(), plannedError(validation.status(), validation.error()));
        return;
      }
      var timedOut = new AtomicBoolean();
      ScheduledFuture<?> timeout =
          requestTimeouts.schedule(
              () -> {
                if (timedOut.compareAndSet(false, true)) exchange.close();
              },
              requestTimeoutMillis,
              TimeUnit.MILLISECONDS);
      byte[] body;
      try {
        body =
            exchange
                .getRequestBody()
                .readNBytes((int) Math.min(maxBodyBytes + 1, Integer.MAX_VALUE));
      } catch (IOException error) {
        if (timedOut.get()) return;
        throw error;
      } finally {
        timeout.cancel(false);
      }
      if (timedOut.get()) return;
      if (body.length > maxBodyBytes) {
        sendOutcome(exchange, "request_too_large", null);
        return;
      }
      String bodyText = new String(body, StandardCharsets.UTF_8);
      HttpServerPolicy.RoutePlan route =
          policy.planRoute(
              exchange.getRequestMethod(),
              exchange.getRequestURI().toString(),
              bodyText,
              exchange.getRequestHeaders().getFirst("Accept"));
      switch (route.action()) {
        case "health" -> sendJson(exchange, 200, healthBody());
        case "run" -> run(exchange, route);
        case "stream" -> stream(exchange, route);
        case "events" -> events(exchange, route);
        case "approval_lookup" -> lookup(exchange, route);
        case "approval_resume" -> resume(exchange, route);
        default -> sendOutcome(exchange, "not_found", route.path() == null ? "/" : route.path());
      }
    } catch (IllegalArgumentException error) {
      sendOutcome(exchange, "bad_request", error.getMessage());
    } catch (Exception error) {
      sendOutcome(exchange, "server_error", error.getMessage());
    } finally {
      exchange.close();
    }
  }

  private void run(HttpExchange exchange, HttpServerPolicy.RoutePlan route) throws IOException {
    try {
      sendJson(exchange, 200, agent.run.apply(route.prompt() == null ? "" : route.prompt()));
    } catch (ApprovalRequiredException error) {
      if (agent.onApprovalRequired != null) agent.onApprovalRequired.accept(error);
      ObjectNode approvalRequest = JSON.createObjectNode()
          .put("outcome", "approval_required")
          .put("snapshot_id", error.snapshotId())
          .put("reason", error.reason());
      if (publicBaseUrl != null) approvalRequest.put("public_base_url", publicBaseUrl);
      approvalRequest.set("action", error.action().deepCopy());
      JsonNode approvalPlan = client.invoke("server.response_plan", approvalRequest);
      if (webhookUrl != null && !webhookUrl.isEmpty()) {
        Map<String, Object> webhook = new LinkedHashMap<>();
        webhook.put("url", webhookUrl);
        webhook.put("host", listener.getInetAddress().getHostAddress());
        webhook.put("port", listener.getLocalPort());
        if (publicBaseUrl != null) webhook.put("public_base_url", publicBaseUrl);
        webhook.put("snapshot_id", error.snapshotId());
        webhook.put("reason", error.reason());
        webhook.put("action", error.action());
        webhook.put("timeout_seconds", webhookTimeoutSeconds);
        client.invoke("server.notify_webhook", JSON.valueToTree(webhook));
      }
      sendJson(exchange, approvalPlan.path("status").asInt(), approvalPlan.path("data"));
    } catch (Exception error) {
      sendOutcome(exchange, "server_error", error.getMessage());
    }
  }

  private void stream(HttpExchange exchange, HttpServerPolicy.RoutePlan route) throws IOException {
    if (agent.stream == null) {
      sendOutcome(exchange, "not_configured", "Agent streaming is not configured");
      return;
    }
    boolean ndjson = route.ndjson();
    JsonNode streamPlan = client.invoke("server.stream_plan", JSON.valueToTree(Map.of("format", ndjson ? "ndjson" : "sse")));
    exchange.getResponseHeaders().set("Content-Type", streamPlan.path("content_type").asText());
    exchange.getResponseHeaders().set("Cache-Control", streamPlan.path("cache_control").asText());
    exchange.getResponseHeaders().set("Connection", streamPlan.path("connection").asText());
    exchange.sendResponseHeaders(streamPlan.path("status").asInt(), 0);
    var cancelled = new AtomicBoolean();
    try (var output = exchange.getResponseBody()) {
      try {
        for (JsonNode event :
            agent.stream.stream(route.prompt() == null ? "" : route.prompt(), cancelled::get)) {
          Map<String, Object> request = new LinkedHashMap<>();
          request.put("format", ndjson ? "ndjson" : "sse");
          request.put("event_source", ndjson ? null : "agent");
          request.put("data", event);
          String item = client.invoke("server.stream_record", JSON.valueToTree(request)).path("record").asText();
          output.write(item.getBytes(StandardCharsets.UTF_8));
          output.flush();
        }
      } catch (Exception error) {
        cancelled.set(true);
        String message = error.getMessage() == null ? "Stream failed" : error.getMessage();
        Map<String, Object> request = new LinkedHashMap<>();
        request.put("format", ndjson ? "ndjson" : "sse");
        request.put("event_type", ndjson ? null : "error");
        ObjectNode errorData = JSON.createObjectNode().put("error", message);
        request.put("event_source", "error");
        request.put("data", errorData);
        String frame = client.invoke("server.stream_record", JSON.valueToTree(request)).path("record").asText();
        try {
          output.write(frame.getBytes(StandardCharsets.UTF_8));
          output.flush();
        } catch (IOException disconnected) {
          /* The client has already left. */
        }
      }
    }
  }

  private String encodeSse(JsonNode data, String eventType) {
    if (eventType == null && data.has("event_type") && data.get("event_type").isTextual()) {
      eventType = data.get("event_type").asText();
    }
    Map<String, Object> request = new LinkedHashMap<>();
    request.put("event_type", eventType);
    request.put("data", data);
    request.put("format", "sse");
    return client.invoke("server.stream_record", JSON.valueToTree(request)).path("record").asText();
  }

  private void events(HttpExchange exchange, HttpServerPolicy.RoutePlan route) throws IOException {
    if (agent.events == null) {
      sendOutcome(exchange, "not_configured", "Agent event stream is not configured");
      return;
    }
    JsonNode streamPlan = client.invoke("server.stream_plan", JSON.valueToTree(Map.of("format", "sse")));
    exchange.getResponseHeaders().set("Content-Type", streamPlan.path("content_type").asText());
    exchange.getResponseHeaders().set("Cache-Control", streamPlan.path("cache_control").asText());
    exchange.getResponseHeaders().set("Connection", streamPlan.path("connection").asText());
    exchange.sendResponseHeaders(streamPlan.path("status").asInt(), 0);
    var cancelled = new AtomicBoolean();
    try (var output = exchange.getResponseBody()) {
      try {
        for (JsonNode event :
            agent.events.events(route.topic() == null ? "*" : route.topic(), cancelled::get)) {
          Map<String, Object> request = new LinkedHashMap<>();
          request.put("format", "sse");
          request.put("event_source", "bus");
          request.put("data", event);
          String item = client.invoke("server.stream_record", JSON.valueToTree(request)).path("record").asText();
          output.write(item.getBytes(StandardCharsets.UTF_8));
          output.flush();
        }
      } catch (Exception disconnectedOrFailed) {
        cancelled.set(true);
        // Event streams end when the host callback fails or the client disconnects.
      }
    }
  }

  private void lookup(HttpExchange exchange, HttpServerPolicy.RoutePlan route) throws IOException {
    if (agent.lookupApproval == null) {
      sendOutcome(exchange, "not_configured", "Approval lookup is not configured");
      return;
    }
    try {
      sendJson(exchange, 200, agent.lookupApproval.apply(route.snapshotId()));
    } catch (Exception error) {
      sendOutcome(exchange, "lookup_error", error.getMessage());
    }
  }

  private void resume(HttpExchange exchange, HttpServerPolicy.RoutePlan route) throws IOException {
    if (agent.resume == null) {
      sendOutcome(exchange, "not_configured", "Approval resume is not configured");
      return;
    }
    try {
      sendJson(
          exchange,
          200,
          agent.resume.resume(route.snapshotId(), route.approved(), route.feedback()));
    } catch (Exception error) {
      sendOutcome(exchange, "server_error", error.getMessage());
    }
  }

  private static long parseContentLength(String header) {
    if (header == null) return 0;
    try {
      long length = Long.parseLong(header);
      if (length < 0) throw new NumberFormatException();
      return length;
    } catch (NumberFormatException error) {
      throw new IllegalArgumentException("Invalid Content-Length");
    }
  }

  private JsonNode plannedError(int status, String message) {
    Map<String, Object> data = new LinkedHashMap<>();
    if (message != null) data.put("error", message);
    JsonNode plan = client.invoke(
        "server.response_plan", JSON.valueToTree(Map.of("status", status, "data", data)));
    try {
      return JSON.readTree(plan.path("body").asText("{}"));
    } catch (IOException error) {
      throw new IllegalStateException("Rust returned an invalid HTTP response body", error);
    }
  }

  private JsonNode outcomePlan(String outcome, String message) {
    Map<String, Object> request = new LinkedHashMap<>();
    request.put("outcome", outcome);
    if (message != null) request.put("error", message);
    return client.invoke("server.response_plan", JSON.valueToTree(request));
  }

  private void sendOutcome(HttpExchange exchange, String outcome, String message)
      throws IOException {
    sendPlan(exchange, outcomePlan(outcome, message));
  }

  private void sendPlan(HttpExchange exchange, JsonNode encoded) throws IOException {
    byte[] body = encoded.path("body").asText().getBytes(StandardCharsets.UTF_8);
    exchange.getResponseHeaders().set("Content-Type", encoded.path("content_type").asText());
    exchange.getResponseHeaders().set("Connection", encoded.path("connection").asText());
    exchange.sendResponseHeaders(encoded.path("status").asInt(), body.length);
    exchange.getResponseBody().write(body);
  }

  private void sendRawOutcome(Socket client, String outcome, String message) throws IOException {
    JsonNode encoded = outcomePlan(outcome, message);
    byte[] body = encoded.path("body").asText().getBytes(StandardCharsets.UTF_8);
    var output = client.getOutputStream();
    output.write(("HTTP/1.1 " + encoded.path("status").asInt() + " "
        + encoded.path("reason_phrase").asText("Error") + "\r\nContent-Type: "
        + encoded.path("content_type").asText() + "\r\nContent-Length: " + body.length
        + "\r\nConnection: " + encoded.path("connection").asText() + "\r\n\r\n")
        .getBytes(StandardCharsets.US_ASCII));
    output.write(body);
    output.flush();
  }

  private void sendJson(HttpExchange exchange, int status, JsonNode value)
      throws IOException {
    sendPlan(exchange, responsePlan(status, value));
  }

  private JsonNode responsePlan(int status, JsonNode value) {
    JsonNode safeValue = value == null ? JSON.nullNode() : value;
    Map<String, Object> request = new LinkedHashMap<>();
    request.put("status", status);
    request.put("data", safeValue);
    return client.invoke("server.response_plan", JSON.valueToTree(request));
  }

  private JsonNode healthBody() {
    return client
        .invoke("server.response_plan", JSON.valueToTree(Map.of("outcome", "health")))
        .path("data");
  }

  private static long defaultMaxBodyBytes(IshClient client, String host) {
    JsonNode plan =
        client.invoke(
            "server.validate_bind",
            JSON.valueToTree(Map.of("host", host, "has_auth_token", false)));
    return plan.path("max_body_bytes").asLong();
  }

  @Override
  public void close() {
    started = false;
    try {
      listener.close();
    } catch (IOException ignored) {
    }
    proxyWorkers.shutdownNow();
    server.stop(0);
    requestTimeouts.shutdownNow();
  }
}
