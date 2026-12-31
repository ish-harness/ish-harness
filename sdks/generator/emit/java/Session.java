package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.NullNode;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.function.Consumer;
import java.util.Optional;
import java.util.concurrent.Callable;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.CompletionStage;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutionException;
import io.github.ishharness.errors.IshError;
import io.github.ishharness.internal.Errors;
import io.github.ishharness.internal.HostErrors;
import io.github.ishharness.internal.Wire;
import io.github.ishharness.internal.Native;

/** The completion session of one call (or of a retained object): the handlers of the call by callback name, the requests Rust has outstanding and the notices Rust sends with request id 0. */
final class Session implements Native.Sink {
  static <T> void bind(List<T> items, java.util.function.Function<T, String> name,
                       java.util.function.Function<T, Route> route, Map<String, Route> routes, List<String> names) {
    var facts = Wire.object().arrayNode();
    for (T item : items) facts.addObject().put("name", name.apply(item)).put("given", route.apply(item) != null);
    var plan = Wire.readEnvelope(Ish.library().unionVariant("HostBindings", Wire.text(facts)));
    for (var binding : plan.path("bindings")) {
      String key = binding.path("name").asText();
      names.add(key);
      routes.put(key, route.apply(items.get(binding.path("index").asInt())));
    }
  }

  static com.fasterxml.jackson.databind.node.ObjectNode registered(com.fasterxml.jackson.databind.node.ObjectNode body,
      String field, List<String> names, String by, boolean fallback, boolean omit) {
    var registration = Wire.object();
    registration.put("field", field).put("by", by).put("fallback", fallback).put("omit_when_fallback", omit);
    registration.set("names", Wire.fromPlain(names));
    var plan = Wire.readEnvelope(Ish.library().unionVariant("HostRegisteredBody",
        Wire.text(Wire.fromPlain(List.of(Wire.text(body), registration)))));
    return (com.fasterxml.jackson.databind.node.ObjectNode) Wire.parse(plan.path("text").asText());
  }

  static void registerTools(String handle, String kind, List<Tool> tools, Map<String, Route> served, Map<String, Route> routes, List<String> names) {
    var input = Wire.object();
    input.put("handle", handle);
    input.put("kind", kind);
    var entries = input.putArray("entries");
    for (Tool tool : tools) {
      var entry = entries.addObject();
      entry.set("descriptor", tool.wire());
      entry.put("has_handler", Routes.tool(tool) != null);
    }
    var plan = Wire.readEnvelope(Ish.library().unionVariant("HostMcpRegister", Wire.text(input)));
    plan.path("installations").forEach(binding ->
      served.put(binding.path("handler").textValue(), Routes.tool(tools.get(binding.path("index").intValue()))));
    plan.path("handlers").forEach(name -> {
      names.add(name.textValue());
      routes.put(name.textValue(), served.get(name.textValue()));
    });
  }

  /** What a route does with one request: run the handler and answer with its result, now or later. */
  @FunctionalInterface
  interface Route {
    CompletableFuture<JsonNode> serve(String name, JsonNode arguments, Cancellation cancel, long id) throws Exception;
  }

  /**
   * The answer of a function whose type allows any value: a stage (a future) is asynchronous work, never a value of its own. Rust is told once,
   * and refuses it in a blocking call; the work runs already, so its request keeps its Cancellation until it ends, and its answer is not sent.
   */
  static CompletableFuture<JsonNode> plain(long id, Object value) {
    boolean sent = Wire.later(value) == null || Wire.hostAccepted("await", Ish.library().callbackAnswersLater(id));
    return settled(value).thenApply(answer -> sent ? answer : NullNode.getInstance());
  }

  private static CompletableFuture<JsonNode> settled(Object value) {
    CompletionStage<?> later = Wire.later(value);
    return later == null ? CompletableFuture.completedFuture(Wire.fromPlain(value)) : later.toCompletableFuture().thenCompose(Session::settled);
  }

  /** The bit of the handlers argument that marks a blocking call: Rust then serves the call's handlers one at a time. */

  /**
   * The work of one request. A handler registered as asynchronous is invoked only when Rust says that its call waits for it (0); any other answer
   * means that Rust ended the request, and ignores what is sent for it.
   */
  static CompletableFuture<JsonNode> work(long id, Callable<CompletableFuture<JsonNode>> invoke, boolean asynchronous) throws Exception {
    return asynchronous && !Wire.hostAccepted("await", Ish.library().callbackAnswersLater(id)) ? CompletableFuture.completedFuture(NullNode.getInstance()) : invoke.call();
  }

  /** The key Rust keeps as user data. */
  final long key;
  /** The envelope of a spawned call, completed by the `__ish_done` notice. */
  final CompletableFuture<String> done = new CompletableFuture<>();

  private final Map<String, Route> routes;
  private final Route fallback;
  private final boolean allowAsync;
  private final Map<Long, Cancellation> pending = new ConcurrentHashMap<>();
  private final Map<Long, Throwable> failures = new ConcurrentHashMap<>();
  private static final java.lang.ref.Cleaner CLEANER = java.lang.ref.Cleaner.create();
  private final long causeId;
  private final List<String> closed;
  private final Map<String, Consumer<String>> notices = Map.of("cancel", this::cancelNotice,
      "done", args -> { release(); done.complete(args); }, "closed", args -> release());
  private volatile long callToken;

  Session(Map<String, Route> routes, Route fallback, boolean allowAsync, List<String> closed) {
    this.routes = routes;
    this.fallback = fallback;
    this.allowAsync = allowAsync;
    this.closed = closed;
    this.key = Ish.library().register(this);
    this.causeId = cause("new", 0, null).path("session").longValue();
    long id = causeId;
    CLEANER.register(this, () -> cause("forget", id, null));
  }

  private static JsonNode cause(String action, long session, Long id) {
    String input = "{\"action\":\"" + action + "\",\"session\":" + session + ",\"id\":\"" + id + "\"}";
    return Wire.readEnvelope(Ish.library().unionVariant("HostCauses", input));
  }

  /** The token the call runs under (0: none): the parent of every handler's Cancellation. */
  void callToken(long token) { callToken = token; }

  /** The bit a call of this session or-s into its handlers argument: set for a blocking call only. */
  int callMask(int mask) {
    return Wire.readEnvelope(Ish.library().unionVariant("CallMask",
        "[" + Integer.toUnsignedLong(mask) + "," + allowAsync + "]")).path("mask").intValue();
  }

  /** The error object of a failed request, for the cause of the call's error. */
  Optional<Throwable> failure(long id) {
    JsonNode state = cause("take_local", causeId, id);
    if (!state.path("found").booleanValue()) return Optional.empty();
    return Optional.ofNullable(state.path("remove").booleanValue() ? failures.remove(id) : failures.get(id));
  }

  /** Does what Rust says follows an outcome of this session's stream (StreamDisposition). */
  void follow(String outcome) {
    if (!Wire.readEnvelope(Ish.library().unionVariant("StreamDisposition", Wire.text(Wire.fromPlain(outcome)))).path("drop_causes").booleanValue()) return;
    cause("forget", causeId, null); failures.clear();
  }

  /** Ends the session: Rust sends no further notification. */
  void release() {
    cause("retire", causeId, null);
    Ish.library().unregister(key);
  }

  /** The error of a call that failed because of one of its requests carries that request's error as its cause. */
  IshError withCause(IshError error) {
    JsonNode id = Wire.readEnvelope(Ish.library().unionVariant("WireSelectedId:callback_id", Wire.text(Wire.mapOf(Wire::same).apply(error.getRawDetails())))).path("key");
    Optional.of(id).filter(value -> !value.isNull()).flatMap(value -> failure(value.asLong())).filter(cause -> error.getCause() == null).ifPresent(error::initCause);
    return error;
  }

  /** One host notification, delivered on a Rust thread that must not block. */
  public void notify(long id, String name, String arguments) {
    String kind = Wire.readEnvelope(Ish.library().unionVariant("HostNotify",
        Wire.text(Wire.fromPlain(Map.of("id", id, "name", name, "closed", closed))))).path("kind").asText();
    switch (kind) {
    case "request" -> {
      // Registered here, on Rust's thread, so a __ish_cancel notice that follows always finds the request.
      Cancellation cancel = new Cancellation(callToken);
      pending.put(id, cancel);
      try {
        Thread.ofPlatform().daemon().start(() -> serve(id, name, arguments, cancel));
      } catch (Throwable error) {
        pending.remove(id);
        cancel.releaseId();
        fail(id, error);
      }
    }
    default -> Optional.ofNullable(notices.get(kind)).ifPresent(notice -> notice.accept(arguments));
    }
  }

  private void cancelNotice(String arguments) {
    Wire.field(Wire.readEnvelope(Ish.library().unionVariant("WireSelectedId:id", arguments)), "key").map(key -> pending.get(key.asLong())).ifPresent(cancel -> Thread.ofPlatform().daemon().start(() -> Errors.unheard(() -> cancel.fire(Errors::unheard)))); // a failed cancel and each callback's are warnings
  }

  private Route route(String name) {
    var entries = new ArrayList<>(routes.entrySet());
    var choice = Wire.readEnvelope(io.github.ishharness.internal.Kernel.load().unionVariant("HostDispatch", Wire.text(Wire.fromPlain(Map.of("name", name, "names", entries.stream().map(Map.Entry::getKey).toList(), "fallback", fallback != null)))));
    Wire.field(choice, "failure").ifPresent(failure -> { throw Errors.fromEnvelope(failure, io.github.ishharness.internal.Kernel.load()); });
    int index = choice.path("index").asInt();
    return index < entries.size() ? entries.get(index).getValue() : fallback;
  }

  private void serve(long id, String name, String arguments, Cancellation cancel) {
    try {
      if (Wire.hostAccepted("on_loop", Ish.library().callbackOnLoop(id, 0))) {
        JsonNode result = route(name).serve(name, Wire.parse(arguments), cancel, id).get();
        cancel.releaseId();
        Ish.library().callbackComplete(id, Wire.text(result == null ? NullNode.getInstance() : result));
      }
    } catch (Throwable error) {
      fail(id, error);
    } finally {
      pending.remove(id);
      cancel.releaseId();
    }
  }

  /**
   * Fails the request with the error's report. The error object is kept (the cause of the call's error that names the request) only while
   * Rust may name it: Rust's answer says so (0), and any other answer (a failure its requester answers itself, a request that already
   * ended) drops it.
   */
  private void fail(long id, Throwable thrown) {
    Throwable error = unwrap(thrown);
    failures.put(id, error);
    cause("keep", causeId, id);
    if (!Wire.hostAccepted("failure", Ish.library().callbackFail(id, Wire.text(Errors.report(error)))) &&
        cause("drop", causeId, id).path("remove").booleanValue()) failures.remove(id);
  }

  static Throwable unwrap(Throwable error) {
    return (error instanceof ExecutionException || error instanceof CompletionException) && error.getCause() != null
        ? unwrap(error.getCause())
        : error;
  }
}
