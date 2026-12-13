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
  <T> T callHostOp(String operation, Object req, HostHandlers handlers, Cancellation cancellation, Class<T> type) {{
    Map<String, HostHandler> table = handlers == null ? Map.of() : Map.copyOf(handlers.table());
    Map<String, Object> payload = new LinkedHashMap<>(IshJson.MAPPER.convertValue(req, JSON_OBJECT));
    payload.put("{field}", handlers == null ? List.of() : handlers.names());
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
            f"  public {rs} {name}({rq} request, HostHandlers handlers) {{",
            f"    return callHostOp(OpNames.{const}, request, handlers, null, {rs}.class);", "  }", "",
            f"  /** {name} with a cancellation token: cancelling it cancels the call in Rust. */",
            f"  public {rs} {name}({rq} request, HostHandlers handlers, Cancellation cancellation) {{",
            f"    return callHostOp(OpNames.{const}, request, handlers, cancellation, {rs}.class);", "  }", ""] + async_twins(
        name, rs, [f"{rq} request", "HostHandlers handlers", "Cancellation cancellation"])


def host_taker(op, meth, rq, rs, opname, setter):
    return ["", f"  /** Calls {op!r} with this handle; handlers serves the host handlers Rust dispatches to. */",
            f"  public {rs} {meth}({rq} req, HostHandlers handlers) {{",
            f"    return client.{opname}(req.toBuilder().{setter}(id).build(), handlers);", "  }", "",
            f"  /** {meth} with a cancellation: cancelling it cancels the call in Rust. */",
            f"  public {rs} {meth}({rq} req, HostHandlers handlers, Cancellation cancellation) {{",
            f"    return client.{opname}(req.toBuilder().{setter}(id).build(), handlers, cancellation);", "  }"]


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
         "public final class McpServer {", "  private final IshClient client;", "  private final Object lock = new Object();",
         "  private final String serverName;", "  private final String serverVersion;", "  private String instructions;", "  private Long catalogPageSize;"]
    L += [f"  private final List<Map<String, Object>> {fld} = new ArrayList<>();" for _, fld, _ in fields]
    L += ["  private final Map<String, HostHandler> handlers = new HashMap<>();", "",
          "  /** Creates a server. name and version are reported by initialize; null or empty values leave Rust's defaults (Rust treats an empty value as unset). */",
          "  public McpServer(IshClient client, String name, String version) {", "    this.client = Objects.requireNonNull(client, \"client\");",
          "    this.serverName = name;", "    this.serverVersion = version;", "  }", "",
          "  /** Creates a server with Rust's default name and version. */", "  public McpServer(IshClient client) {", "    this(client, null, null);", "  }", "",
          "  /** Sets the instructions text returned by initialize. */", "  public void setInstructions(String text) {",
          "    synchronized (lock) {", "      instructions = text;", "    }", "  }", "",
          "  /** Sets the items per tools/resources/prompts list page (Rust's default when never set). */",
          "  public void setCatalogPageSize(long size) {", "    synchronized (lock) {", "      catalogPageSize = size;", "    }", "  }", ""]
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
        L += [f"  /** Serves the {name} handler; it receives Rust's input object. */", f"  public void set{pascal(name)}(HostHandler handler) {{", "    synchronized (lock) {",
              f'      handlers.put("{name}", handler);', "    }", "  }", "",
              f"  /** set{pascal(name)} with an asynchronous handler (see HostHandler.async). */",
              f"  public void set{pascal(name)}Async(HostHandler.Async handler) {{", f"    set{pascal(name)}(HostHandler.async(handler));", "  }", ""]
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
          "    HostHandlers table;", "    synchronized (lock) {",
          f"      if (serverName != null) builder.{f(mrq, 'server_name')}(serverName);",
          f"      if (serverVersion != null) builder.{f(mrq, 'server_version')}(serverVersion);",
          f"      if (instructions != null) builder.{f(mrq, 'instructions')}(instructions);",
          f"      if (catalogPageSize != null) builder.{f(mrq, 'catalog_page_size')}(catalogPageSize);"]
    L += [f"      if (!{fld}.isEmpty()) builder.{fld}(List.copyOf({fld}));" for _, fld, _ in fields]
    L += ["      table = new HostHandlers(handlers);", "    }", f"    return client.mcpServerHandle(builder.{f(mrq, 'request')}(request).build(), table, cancellation).{f(mrs, 'response')}();", "  }", ""]
    L += async_twins("handleRequest", "Map<String, Object>", ["Object request", "Cancellation cancellation"])
    read, write = spec.host_ops["mcp.server.serve_stdio"]["reserved"]
    srq, srs = typed["mcp.server.serve_stdio"]
    L += ["  /** Serves one JSON-RPC message per line from input, writing each response as one line to output, until input ends (Rust's",
          "   * mcp.server.serve_stdio: framing, line limit and error responses are Rust's). A null stream is the process's standard",
          "   * input or output, read and written by Rust. Returns the number of messages handled; cancelling the token cancels the",
          "   * loop in Rust. */",
          "  public long serveStdio(java.io.InputStream input, java.io.OutputStream output, Cancellation cancellation) {",
          "    return serve(input == null ? null : args -> {",
          '      byte[] buffer = new byte[((Number) args.get("max_bytes")).intValue()];',
          "      int read = input.read(buffer);", "      return read <= 0 ? \"\" : Base64.getEncoder().encodeToString(java.util.Arrays.copyOf(buffer, read));",
          "    }, output == null ? null : args -> {",
          '      output.write(String.valueOf(args.get("data")).getBytes(java.nio.charset.StandardCharsets.UTF_8));', "      output.flush();", "      return null;",
          "    }, cancellation);", "  }", "",
          "  /** serveStdio without a cancellation token. */",
          "  public long serveStdio(java.io.InputStream input, java.io.OutputStream output) {", "    return serveStdio(input, output, null);", "  }", "",
          "  /** serveStdio over the process's standard input and output, read and written by Rust. */",
          "  public long serveStdio() {", "    return serveStdio((java.io.InputStream) null, null, null);", "  }", "",
          "  /** serveStdio over text streams (UTF-8 on the wire). */",
          "  public long serveStdio(java.io.Reader input, java.io.Writer output, Cancellation cancellation) {",
          "    java.nio.charset.CharsetEncoder encoder = java.nio.charset.StandardCharsets.UTF_8.newEncoder();",
          "    return serve(args -> {",
          '      char[] chars = new char[((Number) args.get("max_bytes")).intValue() / 4 + 1];',
          "      int read = input.read(chars);", "      if (read <= 0) return \"\";",
          "      java.nio.ByteBuffer bytes = encoder.encode(java.nio.CharBuffer.wrap(chars, 0, read));",
          "      byte[] data = new byte[bytes.remaining()];", "      bytes.get(data);", "      return Base64.getEncoder().encodeToString(data);",
          "    }, args -> {", '      output.write(String.valueOf(args.get("data")));', "      output.flush();", "      return null;", "    }, cancellation);", "  }", "",
          "  /** serveStdio over text streams without a cancellation token. */",
          "  public long serveStdio(java.io.Reader input, java.io.Writer output) {", "    return serveStdio(input, output, null);", "  }", "",
          *async_twins("serveStdio", "long", ["java.io.InputStream input", "java.io.OutputStream output", "Cancellation cancellation"]),
          *async_twins("serveStdio", "long", ["java.io.Reader input", "java.io.Writer output", "Cancellation cancellation"]),
          "  /** serveStdioAsync over the process's standard input and output. */",
          "  public java.util.concurrent.CompletableFuture<Long> serveStdioAsync() {", "    return serveStdioAsync((java.io.InputStream) null, null, null);", "  }", "",
          "  private long serve(HostHandler read, HostHandler write, Cancellation cancellation) {",
          f"    {srq}.Builder builder = {srq}.builder();", "    HostHandlers table;", "    synchronized (lock) {",
          f"      if (serverName != null) builder.{f(srq, 'server_name')}(serverName);",
          f"      if (serverVersion != null) builder.{f(srq, 'server_version')}(serverVersion);",
          f"      if (instructions != null) builder.{f(srq, 'instructions')}(instructions);",
          f"      if (catalogPageSize != null) builder.{f(srq, 'catalog_page_size')}(catalogPageSize);"]
    L += [f"      if (!{fld}.isEmpty()) builder.{fld}(List.copyOf({fld}));" for _, fld, _ in fields]
    L += ["      table = new HostHandlers(handlers);", "    }",
          f'    if (read != null) table.add("{read}", read);', f'    if (write != null) table.add("{write}", write);',
          f"    return client.mcpServerServeStdio(builder.build(), table, cancellation).{f(srs, 'messages')}();", "  }", "}"]
    files = {"McpServer": L}

    # ---- A2ARouter ----
    t = lambda op: typed[op][0]
    r = lambda op: typed[op][1]
    b = lambda op: f"{t(op)}.builder().{f(t(op), 'handle')}(handle)"
    crq, crs = typed["a2a.create"]
    srq, srs = typed["a2a.message.send"]
    mcrq, mcrs = typed["a2a.message.create"]
    A = [f"/** An A2A message log whose endpoints are host handlers. Rust creates, routes and records messages; send routes through Rust, which",
         " * calls the recipient's handler. */",
         "public final class A2ARouter implements AutoCloseable {", "  private final IshClient client;", "  private final String handle;",
         "  private final Map<String, HostHandler> endpoints = new java.util.concurrent.ConcurrentHashMap<>();", "",
         "  /** Creates the Rust message log; null limits leave Rust's defaults. */",
         "  public A2ARouter(IshClient client, Long maxMessages, Long maxBytes) {", "    this.client = Objects.requireNonNull(client, \"client\");",
         f"    {crq}.Builder builder = {crq}.builder();",
         f"    if (maxMessages != null) builder.{f(crq, 'max_messages')}(maxMessages);", f"    if (maxBytes != null) builder.{f(crq, 'max_bytes')}(maxBytes);",
         f"    handle = client.a2aCreate(builder.build()).{f(crs, 'handle')}();", "  }", "",
         "  /** Creates the Rust message log with its default history limits. */", "  public A2ARouter(IshClient client) {", "    this(client, null, null);", "  }", "",
         "  /** The Rust handle id every operation of this router runs on. */", "  public String handle() {", "    return handle;", "  }", "",
         "  /** Registers the endpoint in Rust and serves it with handler (called with the message Rust dispatches). */",
         "  public void registerEndpoint(String name, HostHandler handler) {", '    if (handler == null) throw new IshException("endpoint handler is required");',
         f"    client.a2aEndpointRegister({b('a2a.endpoint.register')}.{f(t('a2a.endpoint.register'), 'name')}(name).build());", "    endpoints.put(name, handler);", "  }", "",
         "  /** registerEndpoint with an asynchronous handler (see HostHandler.async). */",
         "  public void registerEndpointAsync(String name, HostHandler.Async handler) {", "    registerEndpoint(name, HostHandler.async(handler));", "  }", "",
         "  /** Removes the endpoint in Rust and drops its handler; reports whether Rust knew the endpoint. */",
         "  public boolean unregisterEndpoint(String name) {",
         f"    {r('a2a.endpoint.unregister')} out = client.a2aEndpointUnregister({b('a2a.endpoint.unregister')}.{f(t('a2a.endpoint.unregister'), 'name')}(name).build());", "    endpoints.remove(name);",
         f"    return Boolean.TRUE.equals(out.{f(r('a2a.endpoint.unregister'), 'removed')}());", "  }", "",
         "  /** Routes message through Rust: {status: dispatched, result} with the recipient handler's result, or Rust's",
         "   * unknown_recipient / history_full answer. A failing handler fails the call; its exception is the IshException's cause. */",
         f"  public {srs} send(Map<String, Object> message) {{", "    return send(message, null);", "  }", "",
         "  /** send with a cancellation token: cancelling it cancels the call in Rust. */",
         f"  public {srs} send(Map<String, Object> message, Cancellation cancellation) {{",
         f"    return client.a2aMessageSend({b('a2a.message.send')}.{f(srq, 'message')}(message).build(), new HostHandlers(endpoints), cancellation);", "  }", "",
         *async_twins("send", srs, ["Map<String, Object> message", "Cancellation cancellation"]),
         "  /** Creates one message (Rust assigns its identity) and sends it; returns what send returns. */",
         f"  public {srs} request(String sender, String recipient, String action, Object payload) {{",
         "    return request(sender, recipient, action, payload, null);", "  }", "",
         "  /** request with a cancellation: cancelling it cancels the call in Rust. */",
         f"  public {srs} request(String sender, String recipient, String action, Object payload, Cancellation cancellation) {{",
         "    return send(createMessage(sender, recipient, action, payload, null), cancellation);", "  }", "",
         *async_twins("request", srs, ["String sender", "String recipient", "String action", "Object payload", "Cancellation cancellation"]),
         "  /** Asks Rust to build a message (identity and timestamp are Rust's) and returns it for send. */",
         "  public Map<String, Object> createMessage(String sender, String recipient, String action, Object payload, String correlationId) {",
         f"    {mcrq}.Builder builder = {b('a2a.message.create')}.{f(mcrq, 'sender')}(sender).{f(mcrq, 'recipient')}(recipient).{f(mcrq, 'action')}(action).{f(mcrq, 'payload')}(payload);",
         f"    if (correlationId != null) builder.{f(mcrq, 'correlation_id')}(correlationId);",
         f"    return IshJson.MAPPER.convertValue(client.a2aMessageCreate(builder.build()).{f(mcrs, 'message')}(), JSON_OBJECT);", "  }", "",
         "  /** Records and routes a message in Rust without running a handler; returns Rust's routing answer. */",
         f"  public {r('a2a.message.route')} route(Map<String, Object> message) {{",
         f"    return client.a2aMessageRoute({b('a2a.message.route')}.{f(t('a2a.message.route'), 'message')}(message).build());", "  }", "",
         "  /** Appends a message to the Rust log; false when Rust refuses it. */",
         "  public boolean appendMessage(Map<String, Object> message) {",
         f"    return client.a2aMessageAppend({b('a2a.message.append')}.{f(t('a2a.message.append'), 'message')}(message).build()).{f(r('a2a.message.append'), 'appended')}();", "  }", "",
         "  /** The logged messages, optionally of one correlation id (null: all) and at most limit of them (null: Rust's default). */",
         f"  public List<Object> history(String correlationId, Long limit) {{",
         f"    {t('a2a.history')}.Builder builder = {b('a2a.history')};",
         f"    if (correlationId != null) builder.{f(t('a2a.history'), 'correlation_id')}(correlationId);",
         f"    if (limit != null) builder.{f(t('a2a.history'), 'limit')}(limit);",
         f"    return List.copyOf(client.a2aHistory(builder.build()).{f(r('a2a.history'), 'messages')}());", "  }", "",
         "  /** Rust's message log statistics. */",
         f"  public {r('a2a.stats')} stats() {{", f"    return client.a2aStats({b('a2a.stats')}.build());", "  }", "",
         "  /** Empties the Rust message log. */",
         "  public void clear() {", f"    client.a2aClear({b('a2a.clear')}.build());", "  }", "",
         "  private static final com.fasterxml.jackson.core.type.TypeReference<Map<String, Object>> JSON_OBJECT = new com.fasterxml.jackson.core.type.TypeReference<>() {};", "",
         "  /** Releases the Rust handle and drops every endpoint handler. */", "  @Override", "  public void close() {", "    client.closeHandle(handle);", "    endpoints.clear();", "  }", "}"]
    files["A2ARouter"] = A

    # ---- ACPServer ----
    (fixed,) = acp["fixed"]
    srq2, _ = typed["acp.serve_rpc"]
    ssrq, _ = typed["acp.session_status"]
    P = ["/** Serves ACP JSON-RPC. Rust plans every message and completes prompt turns; the runner (setRunner) is called only when Rust",
         " * asks for an agent turn (handler '" + fixed + "'). */",
         "public final class ACPServer implements AutoCloseable {", "  /** Runs the host agent turn Rust asks for; sessionId is empty when Rust names no session. */",
         "  @FunctionalInterface", "  public interface TurnRunner {", "    String run(String prompt, String sessionId) throws Exception;", "  }", "",
         "  /** An agent turn that completes asynchronously. */", "  @FunctionalInterface", "  public interface AsyncTurnRunner {",
         "    java.util.concurrent.CompletionStage<String> run(String prompt, String sessionId) throws Exception;", "  }", "",
         "  private final IshClient client;", "  private final String handle;", "  private final Map<String, HostHandler> handlers = new java.util.concurrent.ConcurrentHashMap<>();", "",
         "  /** Creates the Rust ACP manager; setRunner (or setRunnerAsync) supplies the agent turns. */", "  public ACPServer(IshClient client) {",
         "    this.client = Objects.requireNonNull(client, \"client\");",
         f"    handle = client.acpCreate().{f(typed['acp.create'][1], 'handle')}();", "  }", "",
         "  /** The Rust handle id every operation of this server runs on. */", "  public String handle() {", "    return handle;", "  }", "",
         "  /** Serves the agent turns Rust asks for with runner. */",
         "  public void setRunner(TurnRunner runner) {", '    if (runner == null) throw new IshException("agent runner is required");',
         f'    handlers.put("{fixed}", args -> {{',
         '      Object prompt = args.get("prompt");', '      Object session = args.get("session_id");',
         '      return runner.run(prompt instanceof String text ? text : "", session instanceof String id ? id : "");', "    });", "  }", "",
         "  /** setRunner with an asynchronous runner: the handler thread waits for the stage. */",
         "  public void setRunnerAsync(AsyncTurnRunner runner) {", '    if (runner == null) throw new IshException("agent runner is required");',
         "    setRunner((prompt, sessionId) -> {", "      try {", "        return runner.run(prompt, sessionId).toCompletableFuture().get();",
         "      } catch (java.util.concurrent.ExecutionException failure) {", "        Throwable cause = failure.getCause();",
         "        if (cause instanceof Exception exception) throw exception;", "        throw failure;", "      }", "    });", "  }", "",
         "  /** Handles one ACP JSON-RPC request line and returns Rust's JSON-RPC response. */",
         "  public Map<String, Object> handleRPC(String request) {", "    return handleRPC(request, null);", "  }", "",
         "  /** handleRPC with a cancellation: cancelling it cancels the call in Rust. */", "  @SuppressWarnings(\"unchecked\")",
         "  public Map<String, Object> handleRPC(String request, Cancellation cancellation) {",
         f"    Object response = client.acpServeRpc({srq2}.builder().{f(srq2, 'handle')}(handle).{f(srq2, 'request')}(request).build(), new HostHandlers(handlers), cancellation).{f(typed['acp.serve_rpc'][1], 'response')}();",
         "    return response instanceof Map<?, ?> map ? (Map<String, Object>) map : null;", "  }", "",
         *async_twins("handleRPC", "Map<String, Object>", ["String request", "Cancellation cancellation"]),
         "  /** The stored status of a session, or null when it has none. */", "  public String sessionStatus(String sessionId) {",
         f"    return client.acpSessionStatus({ssrq}.builder().{f(ssrq, 'handle')}(handle).{f(ssrq, 'session_id')}(sessionId).build()).{f(typed['acp.session_status'][1], 'status')}();", "  }", "",
         "  /** Releases the Rust handle. */", "  @Override", "  public void close() {", "    client.closeHandle(handle);", "  }", "}"]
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
