package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.NullNode;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutionException;
import java.util.function.Consumer;

/** The completion session of one call (or of a retained object): the handlers of the call by callback name, the requests Rust has outstanding and the notices Rust sends with request id 0. */
final class Session {
  /** What a route does with one request: run the handler and answer with its result, now or later. */
  @FunctionalInterface
  interface Route {
    CompletableFuture<JsonNode> serve(String name, JsonNode arguments, CompletableFuture<Void> cancel, long id) throws Exception;
  }

  /** The future of an asynchronous handler: a blocking call refuses it, whether or not it is done. */
  static final class Pending extends CompletableFuture<JsonNode> {}

  /** The work of one request: marked pending when the handler is asynchronous. */
  static CompletableFuture<JsonNode> work(CompletableFuture<JsonNode> result, boolean asynchronous) {
    Pending pending = new Pending();
    return asynchronous ? forward(result, pending) : result;
  }

  private static CompletableFuture<JsonNode> forward(CompletableFuture<JsonNode> from, Pending to) {
    from.whenComplete((value, error) -> Optional.ofNullable(error).ifPresentOrElse(to::completeExceptionally, () -> to.complete(value)));
    return to;
  }

  /** The key Rust keeps as user data. */
  final long key;
  /** The envelope of a spawned call, completed by the `__ish_done` notice. */
  final CompletableFuture<String> done = new CompletableFuture<>();

  private final IshClient client;
  private final Map<String, Route> routes;
  private final Route fallback;
  private final boolean allowAsync;
  private final Map<Long, CompletableFuture<Void>> pending = new ConcurrentHashMap<>();
  private final Map<Long, Throwable> failures = new ConcurrentHashMap<>();
  private final Map<String, Consumer<String>> notices = new ConcurrentHashMap<>();
  private volatile Runnable onClosed = () -> {};

  Session(IshClient client, Map<String, Route> routes, Route fallback, boolean allowAsync, List<String> closed) {
    this.client = client;
    this.routes = routes;
    this.fallback = fallback;
    this.allowAsync = allowAsync;
    notices.put("__ish_cancel", this::cancelRequest);
    notices.put("__ish_done", this::finish);
    closed.forEach(name -> notices.put(name, this::closedNotice));
    this.key = client.library().register(this);
  }

  /** Runs `action` once the session's closed notice arrived. */
  void onClosed(Runnable action) {
    onClosed = action;
  }

  /** The error object of a failed request, for the cause of the call's error. */
  Optional<Throwable> failure(long id) {
    return Optional.ofNullable(failures.remove(id));
  }

  /** Ends the session: Rust sends no further notification. */
  void release() {
    client.library().unregister(key);
  }

  /** The error of a call that failed because of one of its requests carries that request's error as its cause. */
  IshException withCause(IshException error) {
    Optional.ofNullable(error.details.get("callback_id")).filter(JsonNode::isNumber).flatMap(id -> failure(id.asLong())).ifPresent(error::initCause);
    return error;
  }

  /** The call's cancellation primitive fired: every handler's primitive fires. */
  void cancelAll() {
    pending.values().forEach(cancel -> cancel.complete(null));
  }

  /** One host notification, delivered on a Rust thread that must not block. */
  void notify(long id, String name, String arguments) {
    if (id != 0) {
      Thread.ofPlatform().daemon().start(() -> serve(id, name, arguments));
      return;
    }
    notices.getOrDefault(name, text -> {}).accept(arguments);
  }

  private void cancelRequest(String arguments) {
    Optional.ofNullable(pending.get(Json.parse(arguments).path("id").asLong())).ifPresent(cancel -> cancel.complete(null));
  }

  private void finish(String envelope) {
    release();
    done.complete(envelope);
  }

  private void closedNotice(String arguments) {
    release();
    onClosed.run();
  }

  private Route route(String name) {
    return Optional.ofNullable(routes.get(name)).or(() -> Optional.ofNullable(fallback)).orElseThrow(() -> client.require("handler", "not_registered", name));
  }

  private void serve(long id, String name, String arguments) {
    CompletableFuture<Void> cancel = new CompletableFuture<>();
    pending.put(id, cancel);
    try {
      answer(id, route(name).serve(name, Json.parse(arguments), cancel, id));
    } catch (Throwable error) {
      fail(id, error);
    } finally {
      pending.remove(id);
    }
  }

  private void answer(long id, CompletableFuture<JsonNode> work) throws Exception {
    if (work instanceof Pending && !allowAsync) {
      client.library().callbackRejectAsync(id);
      return;
    }
    JsonNode result = Optional.<JsonNode>ofNullable(work.get()).orElse(NullNode.getInstance());
    client.library().callbackComplete(id, Json.text(result));
  }

  private void fail(long id, Throwable thrown) {
    Throwable error = unwrap(thrown);
    failures.put(id, error);
    client.library().callbackFail(id, Json.text(IshException.report(error)));
  }

  private static Throwable unwrap(Throwable error) {
    return error instanceof ExecutionException || error instanceof CompletionException ? unwrap(error.getCause()) : error;
  }
}
