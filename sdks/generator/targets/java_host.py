"""Java emitter for the operations dispatched through ish_ffi_call_with_completion_handlers.

Driven by crates/ish-core/schemas/host-callbacks.json (Spec.host_ops): the HostHandler interface, the Ops helper behind the
typed operation methods that take a handler table, and the McpServer / A2ARouter / ACPServer host classes. No protocol
behaviour lives here: dispatch, handler selection, completion and result encoding are Rust's.
"""

from __future__ import annotations

from pathlib import Path

from spec import BANNER, pascal
from targets.java_forms import async_twins

TEMPLATES = Path(__file__).resolve().parent / "java_templates"

RENAMES = {"messageCreate": "createMessage", "messageAppend": "appendMessage", "messageRoute": "route"}  # the canonical facade names
NOT_DELEGATED = {"endpointRegister", "endpointUnregister"}  # the router keeps Rust's endpoint list and its handler table in step


# MCP handler kinds whose byte[] result is binary content (Rust applies the descriptor's mimeType).
MCP_BINARY_KINDS = {"resource", "template"}


def host_handler_file():
    return "\n".join([
        BANNER, "package io.github.ishharness;", "", "import java.util.Map;", "",
        "/** Serves one named host handler of an operation that dispatches to the host (see",
        " * crates/ish-core/schemas/host-callbacks.json). args is the JSON object Rust passes; any JSON value may be returned. A thrown",
        " * exception is the handler's failure: Rust decides how it is reported. Each call runs on a thread of its own, which is",
        " * interrupted when Rust abandons the call. */",
        "@FunctionalInterface", "public interface HostHandler {", "  Object handle(Map<String, Object> args) throws Exception;", "",
        "  /** A handler that completes asynchronously (the old SDK's CompletionStage form). */", "  @FunctionalInterface", "  interface Async {",
        "    java.util.concurrent.CompletionStage<?> handle(Map<String, Object> args) throws Exception;", "  }", "",
        "  /** Adapts an asynchronous handler: an asynchronous call awaits the stage (a failed stage is the handler's failure, its",
        "   * cause unwrapped); a blocking call refuses one still pending with async_handler_in_sync_call (IshClient.awaitStage). */",
        "  static HostHandler async(Async handler) {", "    java.util.Objects.requireNonNull(handler, \"handler\");",
        "    return args -> IshClient.awaitStage(handler.handle(args), null);", "  }", "}", ""])


def ops_helper(spec):
    field = next(iter(spec.host_ops.values()))["registered_field"]
    assert all(o["registered_field"] == field for o in spec.host_ops.values())
    return f'''\
  private static final com.fasterxml.jackson.core.type.TypeReference<Map<String, Object>> JSON_OBJECT = new com.fasterxml.jackson.core.type.TypeReference<>() {{}};

  // Each handler is served in the call's mode: a blocking call (not on IshClient.background) refuses a pending stage.
  private static Map<String, Callbacks.Handler> hostTool(Map<String, HostHandler> handlers) {{
    boolean blocking = !Boolean.TRUE.equals(IshClient.ASYNC_CALL.get());
    return Map.of("*", (name, args, cancellation) -> {{
      HostHandler handler = handlers.get(name);
      if (handler == null) throw new IllegalStateException("no callback registered for tool '" + name + "'");
      IshClient.BLOCKING_HANDLER.set(blocking);
      try {{
        return IshJson.text(handler.handle(IshJson.MAPPER.convertValue(IshJson.parse(args), JSON_OBJECT)));
      }} finally {{
        IshClient.BLOCKING_HANDLER.remove();
      }}
    }});
  }}

  /** Runs operation through ish_ffi_call_with_completion_handlers. The names in handlers are always sent as '{field}' (also
   * when empty), so Rust never calls the host for a name it cannot serve. */
  <T> T callHostOp(String operation, Object req, Map<String, HostHandler> handlers, Cancellation cancellation, Class<T> type) {{
    Map<String, HostHandler> table = handlers == null ? Map.of() : Map.copyOf(handlers);
    Map<String, Object> payload = new LinkedHashMap<>(IshJson.MAPPER.convertValue(req, JSON_OBJECT));
    payload.put("{field}", new ArrayList<>(table.keySet()));
    CallWithHandlersResponse response = callWithHandlers(new CallWithHandlersRequest(CallWithHandlersRequestOperation.fromValue(operation), payload),
        hostTool(table), cancellation);
    try {{
      return IshJson.MAPPER.convertValue(response, type);
    }} catch (IllegalArgumentException error) {{
      throw new IshException("Rust returned data that does not match the published schema: " + error.getMessage(), null, error);
    }}
  }}
'''


def host_method(op, rq, rs, name, const):
    return [f"  /** Calls Rust operation {op!r}; handlers serves the host handlers Rust dispatches to (ish_ffi_call_with_completion_handlers). */",
            f"  public {rs} {name}({rq} req, Map<String, HostHandler> handlers) {{",
            f"    return callHostOp(OpNames.{const}, req, handlers, null, {rs}.class);", "  }", "",
            f"  /** {name} with a cancellation token: cancelling it cancels the call in Rust. */",
            f"  public {rs} {name}({rq} req, Map<String, HostHandler> handlers, Cancellation cancellation) {{",
            f"    return callHostOp(OpNames.{const}, req, handlers, cancellation, {rs}.class);", "  }", ""] + async_twins(
        name, rs, [f"{rq} req", "Map<String, HostHandler> handlers", "Cancellation cancellation"])


def host_taker(op, meth, rq, rs, opname, setter):
    return ["", f"  /** Calls {op!r} with this handle; handlers serves the host handlers Rust dispatches to. */",
            f"  public {rs} {meth}({rq} req, Map<String, HostHandler> handlers) {{",
            f"    return client.{opname}(req.toBuilder().{setter}(id).build(), handlers);", "  }", "",
            f"  /** {meth} with a cancellation: cancelling it cancels the call in Rust. */",
            f"  public {rs} {meth}({rq} req, Map<String, HostHandler> handlers, Cancellation cancellation) {{",
            f"    return client.{opname}(req.toBuilder().{setter}(id).build(), handlers, cancellation);", "  }"]


def _delegators(info, handle_field, skip):
    """Public methods of the owning class that forward the non-host operations of a handle (the Go struct embeds the handle)."""
    L = []
    for op, meth, rq, rs, no_args in info["takers"]:
        if op in skip or meth in NOT_DELEGATED:
            continue
        name = RENAMES.get(meth, meth)
        L += ["", f"  /** Calls {op!r} with this router's handle. */", f"  public {rs} {name}({rq} req) {{", f"    return {handle_field}.{meth}(req);", "  }"]
        if no_args:
            L += ["", f"  /** Calls {op!r} with this router's handle and no other member. */", f"  public {rs} {name}() {{", f"    return {handle_field}.{meth}();", "  }"]
    return L


def render(spec, T, typed, taker_info, add_file):
    ops = spec.host_ops
    mcp, a2a, acp = ops["mcp.server.handle"], ops["a2a.message.send"], ops["acp.serve_rpc"]
    mrq, mrs = typed["mcp.server.handle"]
    f = lambda t, p: T.fields[t][p][0]
    b64, mime = mcp["binary"]
    tmpl = mcp["name_template"]
    kinds = mcp["kinds"]
    fields = [(kind, f(mrq, fld), key) for kind, fld, key in kinds]

    L = ["/** Serves MCP over JSON-RPC. Rust parses, dispatches and completes every message; the host supplies the tool, resource,",
         " * template, prompt and completion handlers it registers here. Every handler receives the JSON object Rust passes: a tool,",
         " * template or prompt its arguments object, a resource {uri}, the completion handler {reference, argument, context}. A",
         " * byte[] returned by a resource or template handler is sent as binary content with the descriptor's mimeType. */",
         "public final class McpServer {", "  private final Ops client;", "  private final Object lock = new Object();",
         "  private final String serverName;", "  private final String serverVersion;", "  private String instructions;", "  private Long catalogPageSize;"]
    L += [f"  private final List<Map<String, Object>> {fld} = new ArrayList<>();" for _, fld, _ in fields]
    L += ["  private final Map<String, HostHandler> handlers = new HashMap<>();", "",
          "  /** Creates a server. name and version are reported by initialize; null or empty values leave Rust's defaults (Rust treats an empty value as unset). */",
          "  public McpServer(Ops client, String name, String version) {", "    this.client = Objects.requireNonNull(client, \"client\");",
          "    this.serverName = name;", "    this.serverVersion = version;", "  }", "",
          "  /** Creates a server with Rust's default name and version. */", "  public McpServer(Ops client) {", "    this(client, null, null);", "  }", "",
          "  /** Sets the instructions text returned by initialize. */", "  public McpServer setInstructions(String text) {",
          "    synchronized (lock) {", "      instructions = text;", "    }", "    return this;", "  }", "",
          "  /** Sets the items per tools/resources/prompts list page (Rust's default when never set). */",
          "  public McpServer setCatalogPageSize(long size) {", "    synchronized (lock) {", "      catalogPageSize = size;", "    }", "    return this;", "  }", ""]
    for (kind, _, key), (_, fld, _) in zip(kinds, fields):
        name_expr = '"' + tmpl.replace("{kind}", kind).replace("{key}", '" + key')
        binary = kind in MCP_BINARY_KINDS
        htype, atype = "HostHandler", "HostHandler.Async"
        receives = "Rust's input object"
        wrap = "input -> binary(handler.handle(input))" if binary else "handler"
        async_wrap = "HostHandler.async(handler)"
        L += [f"  /** Lists a {kind} descriptor ({key} is required) and serves it with handler, which receives {receives}"
              f"{'; a byte[] result is binary content (Rust applies the descriptor' + chr(39) + 's mimeType)' if binary else ''}. The first descriptor of a {key} wins. */",
              f"  public McpServer add{pascal(kind)}(Map<String, Object> descriptor, {htype} handler) {{",
              f'    Object key = descriptor == null ? null : descriptor.get("{key}");',
              "    if (!(key instanceof String) || handler == null) {", f'      throw new IshException("{kind} needs a string {key} and a handler");', "    }"]
        L += ([] if wrap == "handler" else [f"    HostHandler served = {wrap};"]) + [
              "    synchronized (lock) {", f"      {fld}.add(new LinkedHashMap<>(descriptor));",
              f"      handlers.putIfAbsent({name_expr}, {'handler' if wrap == 'handler' else 'served'});", "    }",
              "    return this;", "  }", "",
              f"  /** add{pascal(kind)} with an asynchronous handler: the handler thread waits for the stage. */",
              f"  public McpServer add{pascal(kind)}Async(Map<String, Object> descriptor, {atype} handler) {{",
              f"    return add{pascal(kind)}(descriptor, handler == null ? null : {async_wrap});", "  }", ""]
    for name in mcp["fixed"]:
        L += [f"  /** Serves the {name} handler; it receives Rust's input object. */", f"  public McpServer set{pascal(name)}(HostHandler handler) {{", "    synchronized (lock) {",
              f'      handlers.put("{name}", handler);', "    }", "    return this;", "  }", "",
              f"  /** set{pascal(name)} with an asynchronous handler (see HostHandler.async). */",
              f"  public McpServer set{pascal(name)}Async(HostHandler.Async handler) {{", f"    return set{pascal(name)}(HostHandler.async(handler));", "  }", ""]
    L += [
          "  // A byte[] resource or template result is binary content (Rust applies the descriptor's mimeType); anything else passes through.",
          "  private static Object binary(Object result) {", "    return result instanceof byte[] bytes ? binaryContent(bytes, null) : result;", "  }", "",
          ]
    L += [f"  /** Wraps bytes as the binary resource result Rust encodes ({b64}, {mime}). */",
          "  public static Map<String, Object> binaryContent(byte[] data, String mimeType) {", "    Map<String, Object> out = new LinkedHashMap<>();",
          f'    out.put("{b64}", Base64.getEncoder().encodeToString(data));', f'    if (mimeType != null && !mimeType.isEmpty()) out.put("{mime}", mimeType);', "    return out;", "  }", "",
          "  /** Handles one JSON-RPC message: a request object or a raw JSON line (Rust answers a malformed line with a parse error).",
          "   * The response is null when the message needs none (a notification). */",
          "  public Map<String, Object> handleRequest(Object request) {", "    return handleRequest(request, null);", "  }", "",
          "  /** handleRequest with a cancellation: cancelling it cancels the call in Rust. */",
          "  public Map<String, Object> handleRequest(Object request, Cancellation cancellation) {", f"    {mrq}.Builder builder = {mrq}.builder();",
          "    Map<String, HostHandler> table;", "    synchronized (lock) {",
          f"      if (serverName != null) builder.{f(mrq, 'server_name')}(serverName);",
          f"      if (serverVersion != null) builder.{f(mrq, 'server_version')}(serverVersion);",
          f"      if (instructions != null) builder.{f(mrq, 'instructions')}(instructions);",
          f"      if (catalogPageSize != null) builder.{f(mrq, 'catalog_page_size')}(catalogPageSize);"]
    L += [f"      if (!{fld}.isEmpty()) builder.{fld}(List.copyOf({fld}));" for _, fld, _ in fields]
    L += ["      table = Map.copyOf(handlers);", "    }", f"    return client.mcpServerHandle(builder.{f(mrq, 'request')}(request).build(), table, cancellation).{f(mrs, 'response')}();", "  }", ""]
    L += async_twins("handleRequest", "Map<String, Object>", ["Object request", "Cancellation cancellation"])
    read, write = spec.host_ops["mcp.server.serve_stdio"]["reserved"]
    srq, srs = typed["mcp.server.serve_stdio"]
    L += ["  /** Serves one JSON-RPC message per line from in, writing each response as one line to out, until in ends (Rust's",
          "   * mcp.server.serve_stdio: framing, line limit and error responses are Rust's). A null stream is the process's standard",
          "   * input or output, read and written by Rust. Returns the number of messages handled; cancelling the token cancels the",
          "   * loop in Rust. */",
          "  public long serveStdio(java.io.InputStream in, java.io.OutputStream out, Cancellation cancellation) {",
          "    return serve(in == null ? null : args -> {",
          '      byte[] buffer = new byte[((Number) args.get("max_bytes")).intValue()];',
          "      int read = in.read(buffer);", "      return read <= 0 ? \"\" : Base64.getEncoder().encodeToString(java.util.Arrays.copyOf(buffer, read));",
          "    }, out == null ? null : args -> {",
          '      out.write(String.valueOf(args.get("data")).getBytes(java.nio.charset.StandardCharsets.UTF_8));', "      out.flush();", "      return null;",
          "    }, cancellation);", "  }", "",
          "  /** serveStdio without a cancellation token. */",
          "  public long serveStdio(java.io.InputStream in, java.io.OutputStream out) {", "    return serveStdio(in, out, null);", "  }", "",
          "  /** serveStdio over the process's standard input and output, read and written by Rust. */",
          "  public long serveStdio() {", "    return serveStdio((java.io.InputStream) null, null, null);", "  }", "",
          "  /** serveStdio over text streams (UTF-8 on the wire). */",
          "  public long serveStdio(java.io.Reader in, java.io.Writer out, Cancellation cancellation) {",
          "    java.nio.charset.CharsetEncoder encoder = java.nio.charset.StandardCharsets.UTF_8.newEncoder();",
          "    return serve(args -> {",
          '      char[] chars = new char[((Number) args.get("max_bytes")).intValue() / 4 + 1];',
          "      int read = in.read(chars);", "      if (read <= 0) return \"\";",
          "      java.nio.ByteBuffer bytes = encoder.encode(java.nio.CharBuffer.wrap(chars, 0, read));",
          "      byte[] data = new byte[bytes.remaining()];", "      bytes.get(data);", "      return Base64.getEncoder().encodeToString(data);",
          "    }, args -> {", '      out.write(String.valueOf(args.get("data")));', "      out.flush();", "      return null;", "    }, cancellation);", "  }", "",
          "  /** serveStdio over text streams without a cancellation token. */",
          "  public long serveStdio(java.io.Reader in, java.io.Writer out) {", "    return serveStdio(in, out, null);", "  }", "",
          *async_twins("serveStdio", "long", ["java.io.InputStream in", "java.io.OutputStream out", "Cancellation cancellation"]),
          *async_twins("serveStdio", "long", ["java.io.Reader in", "java.io.Writer out", "Cancellation cancellation"]),
          "  /** serveStdioAsync over the process's standard input and output. */",
          "  public java.util.concurrent.CompletableFuture<Long> serveStdioAsync() {", "    return serveStdioAsync((java.io.InputStream) null, null, null);", "  }", "",
          "  private long serve(HostHandler read, HostHandler write, Cancellation cancellation) {",
          f"    {srq}.Builder builder = {srq}.builder();", "    Map<String, HostHandler> table;", "    synchronized (lock) {",
          f"      if (serverName != null) builder.{f(srq, 'server_name')}(serverName);",
          f"      if (serverVersion != null) builder.{f(srq, 'server_version')}(serverVersion);",
          f"      if (instructions != null) builder.{f(srq, 'instructions')}(instructions);",
          f"      if (catalogPageSize != null) builder.{f(srq, 'catalog_page_size')}(catalogPageSize);"]
    L += [f"      if (!{fld}.isEmpty()) builder.{fld}(List.copyOf({fld}));" for _, fld, _ in fields]
    L += ["      table = new HashMap<>(handlers);", "    }",
          f'    if (read != null) table.put("{read}", read);', f'    if (write != null) table.put("{write}", write);',
          f"    return client.mcpServerServeStdio(builder.build(), table, cancellation).{f(srs, 'messages')}();", "  }", "}"]
    files = {"McpServer": L}

    # ---- A2ARouter ----
    ai = taker_info["a2a"]
    crq, _ = typed["a2a.create"]
    rrq, _ = typed["a2a.endpoint.register"]
    urq, urs = typed["a2a.endpoint.unregister"]
    srq, srs = typed["a2a.message.send"]
    mcrq, mcrs = typed["a2a.message.create"]
    A = [f"/** An A2A message log whose endpoints are host handlers. Rust creates, routes and records messages; send routes through Rust, which",
         " * calls the recipient's handler. The other a2a.* operations are forwarded to the handle. */",
         "public final class A2ARouter implements AutoCloseable {", "  private final Ops client;", f"  private final {ai['type']} handle;",
         "  private final Map<String, HostHandler> endpoints = new java.util.concurrent.ConcurrentHashMap<>();", "",
         "  /** Creates the Rust message log; a null options is Rust's defaults. */",
         f"  public A2ARouter(Ops client, {crq} options) {{", "    this.client = client;", f"    handle = client.a2aCreateHandle(options == null ? {crq}.builder().build() : options);", "  }", "",
         "  /** Creates the Rust message log with its default history limits. */", "  public A2ARouter(Ops client) {", "    this(client, null);", "  }", "",
         "  /** The Rust handle every operation of this router runs on. */", f"  public {ai['type']} handle() {{", "    return handle;", "  }", "",
         "  /** Registers the endpoint in Rust and serves it with handler (called with the message Rust dispatches). */",
         "  public void registerEndpoint(String name, HostHandler handler) {", '    if (handler == null) throw new IshException("endpoint handler is required");',
         f"    handle.endpointRegister({rrq}.builder().{f(rrq, 'name')}(name).build());", "    endpoints.put(name, handler);", "  }", "",
         "  /** registerEndpoint with an asynchronous handler (see HostHandler.async). */",
         "  public void registerEndpointAsync(String name, HostHandler.Async handler) {", "    registerEndpoint(name, HostHandler.async(handler));", "  }", "",
         "  /** Removes the endpoint in Rust and drops its handler; reports whether Rust knew the endpoint. */",
         "  public boolean unregisterEndpoint(String name) {",
         f"    {urs} out = handle.endpointUnregister({urq}.builder().{f(urq, 'name')}(name).build());", "    endpoints.remove(name);",
         f"    return Boolean.TRUE.equals(out.{f(urs, 'removed')}());", "  }", "",
         "  /** Routes message through Rust: {status: dispatched, result} with the recipient handler's result, or Rust's",
         "   * unknown_recipient / history_full answer. A failing handler fails the call; its exception is the IshException's cause. */",
         f"  public {srs} send(Map<String, Object> message) {{", "    return send(message, null);", "  }", "",
         "  /** send with a cancellation token: cancelling it cancels the call in Rust. */",
         f"  public {srs} send(Map<String, Object> message, Cancellation cancellation) {{",
         f"    return client.a2aMessageSend({srq}.builder().handle(handle.id()).{f(srq, 'message')}(message).build(), Map.copyOf(endpoints), cancellation);", "  }", "",
         *async_twins("send", srs, ["Map<String, Object> message", "Cancellation cancellation"]),
         "  /** Creates one message (Rust assigns its identity) and sends it; returns what send returns. */",
         f"  public {srs} request(String sender, String recipient, String action, Object payload) {{",
         "    return request(sender, recipient, action, payload, null);", "  }", "",
         "  /** request with a cancellation: cancelling it cancels the call in Rust. */",
         f"  public {srs} request(String sender, String recipient, String action, Object payload, Cancellation cancellation) {{",
         f"    Object message = createMessage({mcrq}.builder().{f(mcrq, 'sender')}(sender).{f(mcrq, 'recipient')}(recipient).{f(mcrq, 'action')}(action)"
         f".{f(mcrq, 'payload')}(payload).build()).{f(mcrs, 'message')}();",
         "    return send(IshJson.MAPPER.convertValue(message, JSON_OBJECT), cancellation);", "  }", "",
         *async_twins("request", srs, ["String sender", "String recipient", "String action", "Object payload", "Cancellation cancellation"]),
         "  private static final com.fasterxml.jackson.core.type.TypeReference<Map<String, Object>> JSON_OBJECT = new com.fasterxml.jackson.core.type.TypeReference<>() {};"]
    A += _delegators(ai, "handle", {"a2a.message.send"})
    A += ["", "  /** Releases the Rust handle and drops every endpoint handler. */", "  @Override", "  public void close() {", "    handle.close();", "    endpoints.clear();", "  }", "}"]
    files["A2ARouter"] = A

    # ---- ACPServer ----
    ci = taker_info["acp"]
    (fixed,) = acp["fixed"]
    srq2, _ = typed["acp.serve_rpc"]
    ssrq, _ = typed["acp.session_status"]
    P = ["/** Serves ACP JSON-RPC. Rust plans every message and completes prompt turns; the runner is called only when Rust asks for an agent turn",
         " * (handler '" + fixed + "'). The other acp.* operations are forwarded to the handle. */",
         "public final class ACPServer implements AutoCloseable {", "  /** Runs the host agent turn Rust asks for; sessionId is empty when Rust names no session. */",
         "  @FunctionalInterface", "  public interface Runner {", "    String run(String prompt, String sessionId) throws Exception;", "",
         "    /** Adapts an asynchronous runner (the old SDK's CompletionStage form): the handler thread waits for the stage. */",
         "    static Runner async(AsyncRunner runner) {", '      java.util.Objects.requireNonNull(runner, "runner");',
         "      return (prompt, sessionId) -> {", "        try {", "          return runner.run(prompt, sessionId).toCompletableFuture().get();",
         "        } catch (java.util.concurrent.ExecutionException failure) {", "          Throwable cause = failure.getCause();",
         "          if (cause instanceof Exception exception) throw exception;", "          throw failure;", "        }", "      };", "    }", "  }", "",
         "  /** An agent turn that completes asynchronously. */", "  @FunctionalInterface", "  public interface AsyncRunner {",
         "    java.util.concurrent.CompletionStage<String> run(String prompt, String sessionId) throws Exception;", "  }", "",
         f"  private final {ci['type']} handle;", "  private final Map<String, HostHandler> handlers;", "",
         "  /** Creates the Rust ACP manager. */", "  public ACPServer(Ops client, Runner runner) {", '    if (runner == null) throw new IshException("agent runner is required");',
         "    handle = client.acpCreateHandle();", f'    handlers = Map.of("{fixed}", args -> {{',
         '      Object prompt = args.get("prompt");', '      Object session = args.get("session_id");',
         '      return runner.run(prompt instanceof String text ? text : "", session instanceof String id ? id : "");', "    });", "  }", "",
         "  /** The Rust handle every operation of this server runs on. */", f"  public {ci['type']} handle() {{", "    return handle;", "  }", "",
         "  /** Handles one ACP JSON-RPC request line and returns Rust's JSON-RPC response. */",
         "  public Map<String, Object> handleRPC(String request) {", "    return handleRPC(request, null);", "  }", "",
         "  /** handleRPC with a cancellation: cancelling it cancels the call in Rust. */", "  @SuppressWarnings(\"unchecked\")",
         "  public Map<String, Object> handleRPC(String request, Cancellation cancellation) {",
         f"    Object response = handle.serveRpc({srq2}.builder().{f(srq2, 'request')}(request).build(), handlers, cancellation).{f(typed['acp.serve_rpc'][1], 'response')}();",
         "    return response instanceof Map<?, ?> map ? (Map<String, Object>) map : null;", "  }", "",
         *async_twins("handleRPC", "Map<String, Object>", ["String request", "Cancellation cancellation"]),
         "  /** The stored status of a session, or null when it has none. */", "  public String sessionStatus(String sessionId) {",
         f"    return handle.sessionStatus({ssrq}.builder().{f(ssrq, 'session_id')}(sessionId).build()).{f(typed['acp.session_status'][1], 'status')}();", "  }"]
    P += _delegators(ci, "handle", {"acp.serve_rpc", "acp.complete_turn", "acp.handle_rpc", "acp.session_status"})
    P += ["", "  /** Releases the Rust handle. */", "  @Override", "  public void close() {", "    handle.close();", "  }", "}"]
    files["ACPServer"] = P

    for name, body in files.items():
        add_file(name, body)


def render_templates(spec, src):
    """AsyncDelegationFleet and the AgentHttpServer socket adapter, from java_templates/ with the names Rust publishes
    (Spec.fleet, Spec.server; crates/ish-core/schemas/host-callbacks.json)."""
    srv = spec.server
    tokens = {"@@BANNER@@": BANNER, "@@APPROVAL_KEY@@": srv["approval_key"],
              "@@APPROVAL_CODE@@": spec.error_types["ApprovalRequired"]["codes"][0]}
    tokens.update({"@@" + role.upper() + "@@": name for role, name in srv["roles"].items()})
    files = {}
    for name in ("AsyncDelegationFleet", "AgentHttpServer", "HttpAgentAdapter"):
        text = (TEMPLATES / f"{name}.java.tmpl").read_text(encoding="utf-8")
        for key in sorted(tokens, key=len, reverse=True):
            text = text.replace(key, tokens[key])
        assert "@@" not in text, name
        files[f"{src}/{name}.java"] = text
    return files
