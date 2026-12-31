package io.github.ishharness.conformance;

import io.github.ishharness.*;
import io.github.ishharness.errors.*;
import io.github.ishharness.types.*;

import static io.github.ishharness.conformance.CaseProbes.at;
import static io.github.ishharness.conformance.CaseProbes.inv;
import static io.github.ishharness.conformance.CaseProbes.o;
import static io.github.ishharness.conformance.CaseProbes.s;
import static io.github.ishharness.conformance.CaseProbes.sleep;
import static io.github.ishharness.conformance.CaseProbes.u64;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.io.UncheckedIOException;
import java.net.Socket;
import java.net.SocketTimeoutException;
import java.nio.charset.StandardCharsets;
import java.util.*;

/** http_server_socket: the Rust agent HTTP server over a real socket (main.rs SocketHost and its helpers). */
public final class Sockets {
  private Sockets() {}

  /** The adapter of the socket case: run echoes the prompt ("approve" asks for approval without a snapshot, "fail"
   * fails, "slow" waits for its cancellation), and the stream producer yields one item then fails. Every
   * `__ish_cancel` request id is recorded. */
  static final class SocketHost {
    final Set<String> cancelled = new TreeSet<>();
    final Map<String, Integer> pulls = new HashMap<>();
  }

  private static final SocketHost HOST = new SocketHost();

  static SocketHost socketHost() {
    return HOST;
  }

  private static IshError error(String message) {
    return new IshError(message, java.util.Optional.empty(), java.util.Map.of(), null);
  }

  /** The host handlers of the socket case: `run` echoes (a client that leaves cancels the running handler's token,
   * which `slow` records), `stream` starts a producer that yields one item and then fails. */
  static Map<String, ToolHandler> socketHandlers() {
    Map<String, ToolHandler> handlers = new TreeMap<>();
    handlers.put("run", ToolHandler.blocking((name, args, cancel) -> {
      SocketHost host = socketHost();
      String prompt = s(at(args, "prompt"));
      switch (prompt) {
        case "approve":
          return o("approval_required", o("reason", "needs review", "action", o("tool", "t")));
        case "fail":
          throw error("run failed");
        case "slow": {
          long deadline = System.nanoTime() + 10_000_000_000L;
          while (System.nanoTime() < deadline && !isCancelled(cancel)) {
            sleep(5);
          }
          if (isCancelled(cancel)) {
            synchronized (host.cancelled) {
              host.cancelled.add(s(at(args, "request_id")));
            }
          }
          throw error("cancelled");
        }
        default:
          return o("echo", prompt);
      }
    }));
    handlers.put("stream", Host.toolHandler((name, args) -> {
      synchronized (socketHost().pulls) {
        socketHost().pulls.put(s(at(args, "request_id")), 0);
      }
      return Host.F.nullNode();
    }));
    handlers.put("stream_next", Host.toolHandler((name, args) -> {
      Map<String, Integer> pulls = socketHost().pulls;
      int count;
      synchronized (pulls) {
        count = pulls.merge(s(at(args, "request_id")), 1, Integer::sum);
      }
      if (count == 1) {
        return CaseProbes.parse("{\"events\": [{\"n\": 1}], \"done\": false}");
      }
      throw error("producer failed");
    }));
    handlers.put("stream_close", Host.toolHandler((name, args) -> {
      synchronized (socketHost().pulls) {
        socketHost().pulls.remove(s(at(args, "request_id")));
      }
      return Host.F.nullNode();
    }));
    return handlers;
  }

  private static boolean isCancelled(Cancellation cancel) {
    return cancel != null && cancel.isCancelled();
  }

  private static List<String> namesOf(JsonNode array) {
    List<String> names = new java.util.ArrayList<>();
    array.forEach(item -> names.add(item.asText()));
    return names;
  }

  static io.github.ishharness.HttpServer openSocketServer(List<String> handlers, JsonNode given) {
    Map<String, ToolHandler> table = socketHandlers();
    table.keySet().retainAll(handlers);
    List<Tool> tools = new java.util.ArrayList<>();
    table.forEach((name, handler) -> tools.add(AgentRun.tool(name, null, handler)));
    HttpServerOptionsInit options = new HttpServerOptionsInit();
    if (given != null && !given.isNull()) {
      try {
        HttpServerOptions typed = Host.typed(HttpServerOptions.class, given);
        options.withHost(typed.getHost()).withPort(typed.getPort()).withAuthToken(typed.getAuthToken())
            .withMaxBodyBytes(typed.getMaxBodyBytes()).withRequestTimeoutSeconds(typed.getRequestTimeoutSeconds())
            .withHandlerTimeoutMs(typed.getHandlerTimeoutMs()).withKeepaliveSeconds(typed.getKeepaliveSeconds())
            .withPublicBaseUrl(typed.getPublicBaseUrl()).withWebhookUrl(typed.getWebhookUrl())
            .withWebhookTimeoutSeconds(typed.getWebhookTimeoutSeconds()).withWebhookMaxRedirects(typed.getWebhookMaxRedirects())
            .withStreamEvents(typed.getStreamEvents()).withAllowPrivateWebhooks(typed.getAllowPrivateWebhooks())
            .withMaxConnections(typed.getMaxConnections());
      } catch (IshError error) {
        throw Host.InvokeError.from(error);
      }
    }
    io.github.ishharness.HttpServer server = new io.github.ishharness.HttpServer(tools, options);
    return server;
  }

  /** The case's raw requests are strings of code points below 256, one byte each. */
  static byte[] latin1(String text) {
    ByteArrayOutputStream out = new ByteArrayOutputStream();
    text.codePoints().forEach(c -> out.write(c & 0xff));
    return out.toByteArray();
  }

  /** Send raw bytes and read until the server closes the connection (5 s at most). */
  /** A string, or a list of strings put together (so that one can name an earlier answer). */
  static String joined(JsonNode value) {
    if (!value.isArray()) {
      return value.asText("");
    }
    StringBuilder joined = new StringBuilder();
    value.forEach(part -> joined.append(part.asText("")));
    return joined.toString();
  }

  static String socketExchange(long port, byte[] raw) {
    try (Socket socket = new Socket("127.0.0.1", (int) port)) {
      socket.setSoTimeout(5000);
      OutputStream output = socket.getOutputStream();
      output.write(raw);
      output.flush();
      ByteArrayOutputStream out = new ByteArrayOutputStream();
      InputStream input = socket.getInputStream();
      byte[] buffer = new byte[8192];
      try {
        for (int n = input.read(buffer); n >= 0; n = input.read(buffer)) {
          out.write(buffer, 0, n);
        }
      } catch (SocketTimeoutException timeout) {
        // read_to_end stops at the timeout with what it read
      } catch (IOException ignored) {
        // a reset connection ends the exchange like the Rust runner's ignored read error
      }
      return new String(out.toByteArray(), StandardCharsets.UTF_8);
    } catch (IOException error) {
      throw new UncheckedIOException(error);
    }
  }

  /** `held_connections`: that many connections opened and kept idle (sending nothing) while the requests are sent, then
   * closed; 200 ms after they open, so the server has accepted them. */
  static List<Socket> heldConnections(long port, JsonNode count) {
    List<Socket> held = new ArrayList<>();
    int wanted = count != null && count.isIntegralNumber() ? count.asInt() : 0;
    try {
      for (int index = 0; index < wanted; index++) {
        held.add(new Socket("127.0.0.1", (int) port));
      }
    } catch (IOException error) {
      closeAll(held);
      throw new UncheckedIOException(error);
    }
    if (!held.isEmpty()) {
      sleep(200);
    }
    return held;
  }

  static void closeAll(List<Socket> held) {
    for (Socket socket : held) {
      try {
        socket.close();
      } catch (IOException ignored) {
        // closing an idle connection
      }
    }
  }

  /** `refused_options`: an HttpServer opened with these options must be refused; Rust's error code and message. */
  private static JsonNode refusedServer(JsonNode spec) {
    JsonNode options = spec.get("refused_options");
    if (options == null || options.isNull()) {
      return null;
    }
    List<String> handlers = spec.path("handlers").isArray() ? namesOf(spec.get("handlers")) : List.of("run", "stream", "stream_next", "stream_close");
    try {
      openSocketServer(handlers, options).close();
    } catch (Host.InvokeError error) {
      return o("code", error.code, "error", error.message);
    } catch (IshError error) {
      return o("code", error.getCode(), "error", error.getMessage());
    }
    ObjectNode none = Host.F.objectNode();
    none.putNull("code");
    none.putNull("error");
    return none;
  }

  public static JsonNode httpServerSocketResults(JsonNode testCase) {
    JsonNode spec = at(testCase, "socket");
    JsonNode defaults = inv("server.validate_bind", o());
    try (io.github.ishharness.HttpServer server = openSocketServer(at(spec, "handlers").isArray() ? namesOf(at(spec, "handlers")) : List.of("run", "stream", "stream_next", "stream_close"), at(spec, "options"))) {
      JsonNode handle = Host.F.textNode(io.github.ishharness.internal.Handled.id(server));
      JsonNode before = inv("http_server.address", o("handle", handle));
      JsonNode started = inv("http_server.start", o("handle", handle));
      Long portValue = u64(at(started, "port"));
      long port = portValue == null ? 0 : portValue;
      List<Socket> held = heldConnections(port, spec.get("held_connections"));
      ObjectNode exchanges = Host.F.objectNode();
      JsonNode requests = at(spec, "requests");
      if (requests.isObject()) {
        for (Iterator<Map.Entry<String, JsonNode>> it = requests.fields(); it.hasNext();) {
          Map.Entry<String, JsonNode> request = it.next();
          byte[] raw = latin1(s(request.getValue()));
          exchanges.put(request.getKey(), socketExchange(port, raw));
        }
      }
      closeAll(held);
      // A client that leaves: its running handler is cancelled (__ish_cancel with its request id).
      int beforeCancel = cancelledCount();
      byte[] disconnect = latin1(s(at(spec, "disconnect")));
      // Its handler never answers; an answer within 200 ms is a refusal, as while the server still counts the held connections: 5 s at most.
      long admittedBy = System.nanoTime() + 5_000_000_000L;
      for (boolean silent = false; !silent && System.nanoTime() < admittedBy;) {
        try (Socket socket = new Socket("127.0.0.1", (int) port)) {
          socket.setSoTimeout(200);
          socket.getOutputStream().write(disconnect);
          socket.getOutputStream().flush();
          socket.getInputStream().read();
        } catch (java.net.SocketTimeoutException error) {
          silent = true;
        } catch (java.net.SocketException refused) {
          // the server closed it: the next one is tried
        } catch (IOException error) {
          throw new UncheckedIOException(error);
        }
      }
      long deadline = System.nanoTime() + 5_000_000_000L;
      while (cancelledCount() == beforeCancel && System.nanoTime() < deadline) {
        sleep(10);
      }
      boolean disconnectCancelled = cancelledCount() > beforeCancel;
      JsonNode stopped = inv("http_server.stop", o("handle", handle));
      JsonNode stoppedAgain = inv("http_server.stop", o("handle", handle));
      ObjectNode results = (ObjectNode) o(
          "default_host", at(defaults, "host"),
          "default_port", at(defaults, "port"),
          "default_max_body_bytes", at(defaults, "max_body_bytes"),
          "listening_before_start", at(before, "listening"),
          "started_host", at(started, "host"),
          "started_listening", at(started, "listening"),
          "exchanges", exchanges,
          "client_disconnect_cancelled", disconnectCancelled,
          "stopped", at(stopped, "stopped"),
          "stopped_again", at(stoppedAgain, "stopped"));
      JsonNode refused = refusedServer(spec);
      if (refused != null) {
        results.set("refused", refused);
      }
      return results;
    }
  }

  private static int cancelledCount() {
    synchronized (HOST.cancelled) {
      return HOST.cancelled.size();
    }
  }
}
