package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.NullNode;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.concurrent.Callable;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.CompletionStage;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutionException;
import java.util.function.Consumer;
import io.github.ishharness.errors.IshError;
import io.github.ishharness.internal.Errors;
import io.github.ishharness.internal.HostErrors;
import io.github.ishharness.internal.Wire;
import io.github.ishharness.internal.Native;

/** The completion session of one call (or of a retained object): the handlers of the call by callback name, the requests Rust has outstanding and the notices Rust sends with request id 0. */
final class Session implements Native.Sink {
  /** What a route does with one request: run the handler and answer with its result, now or later. */
  @FunctionalInterface
  interface Route {
    CompletableFuture<JsonNode> serve(String name, JsonNode arguments, Cancellation cancel, long id) throws Exception;
  }

  /** The future of an asynchronous handler, or of an answer a blocking call refuses: a blocking call refuses it, whether or not it is done. Futures made from it stay pending. */
  static class Pending<T> extends CompletableFuture<T> {
    @Override
    public <U> CompletableFuture<U> newIncompleteFuture() {
      return new Pending<>();
    }
  }

  /** The asynchronous work a function answered with: it runs already, so its request keeps its Cancellation until it ends. */
  static final class Running extends Pending<JsonNode> {}

  /** The answer of a function whose type allows any value: a stage (a future) is asynchronous work, never a value of its own. */
  static CompletableFuture<JsonNode> plain(Object value) {
    CompletionStage<?> later = Wire.later(value);
    return later == null ? CompletableFuture.completedFuture(Wire.fromPlain(value)) : forward(later.toCompletableFuture().thenCompose(Session::plain), new Running());
  }

  /** The bit of the handlers argument that marks a blocking call: Rust then serves the call's handlers one at a time. */
  private static final int BLOCKING_CALL_MASK = %%BLOCKING_CALL_MASK%%;

  /** Whether a handler registered as asynchronous is refused: the call is blocking (the refusal comes before the handler is invoked). */
  private static boolean refused(Cancellation cancel, boolean asynchronous) {
    return asynchronous && cancel.blocking();
  }

  /** The work of one request: a handler registered as asynchronous is not invoked in a blocking call (its pending marker is refused); otherwise it is invoked now. */
  static CompletableFuture<JsonNode> work(Cancellation cancel, Callable<CompletableFuture<JsonNode>> invoke, boolean asynchronous) throws Exception {
    return refused(cancel, asynchronous) ? new Pending<>() : settle(invoke.call(), asynchronous);
  }

  private static CompletableFuture<JsonNode> settle(CompletableFuture<JsonNode> result, boolean asynchronous) {
    return asynchronous ? forward(result, new Pending<>()) : result;
  }

  private static CompletableFuture<JsonNode> forward(CompletableFuture<JsonNode> from, Pending<JsonNode> to) {
    from.whenComplete((value, error) -> Optional.ofNullable(error).ifPresentOrElse(to::completeExceptionally, () -> to.complete(value)));
    return to;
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
  private final Map<String, Consumer<String>> notices = new ConcurrentHashMap<>();
  private volatile Runnable onClosed = () -> {};
  private volatile long callToken;

  Session(Map<String, Route> routes, Route fallback, boolean allowAsync, List<String> closed) {
    this.routes = routes;
    this.fallback = fallback;
    this.allowAsync = allowAsync;
    notices.put("__ish_cancel", this::cancelRequest);
    notices.put("__ish_done", this::finish);
    closed.forEach(name -> notices.put(name, this::closedNotice));
    this.key = Ish.library().register(this);
  }

  /** The token the call runs under (0: none): the parent of every handler's Cancellation. */
  void callToken(long token) {
    callToken = token;
  }

  /** The bit a call of this session or-s into its handlers argument: set for a blocking call only. */
  int blockingMask() {
    return allowAsync ? 0 : BLOCKING_CALL_MASK;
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
    Ish.library().unregister(key);
  }

  /** The error of a call that failed because of one of its requests carries that request's error as its cause. */
  IshError withCause(IshError error) {
    Optional.ofNullable(error.getRawDetails().get("callback_id")).filter(JsonNode::isNumber).flatMap(id -> failure(id.asLong())).ifPresent(error::initCause);
    return error;
  }

  /** One host notification, delivered on a Rust thread that must not block. */
  public void notify(long id, String name, String arguments) {
    if (id != 0) {
      // Registered here, on Rust's thread, so a __ish_cancel notice that follows always finds the request.
      Cancellation cancel = new Cancellation(callToken, !allowAsync);
      pending.put(id, cancel);
      try {
        Thread.ofPlatform().daemon().start(() -> serve(id, name, arguments, cancel));
      } catch (Throwable error) {
        pending.remove(id);
        cancel.release();
        fail(id, error);
      }
      return;
    }
    Consumer<String> notice = notices.get(name);
    if (notice != null) {
      notice.accept(arguments);
    }
  }

  /** The request's Cancellation is found here, on Rust's thread; its callbacks (the user's) run on a thread of their own, so the notice returns at once. */
  private void cancelRequest(String arguments) {
    Optional.ofNullable(pending.get(Wire.parse(arguments).path("id").asLong())).ifPresent(cancel -> Thread.ofPlatform().daemon().start(cancel::cancel));
  }

  private void finish(String envelope) {
    release();
    done.complete(envelope);
  }

  /** The session ends here, on Rust's thread; the close function (the user's) runs on a thread of its own, so the notice returns at once. */
  private void closedNotice(String arguments) {
    release();
    Thread.ofPlatform().daemon().start(onClosed);
  }

  private Route route(String name) {
    return Optional.ofNullable(routes.get(name)).or(() -> Optional.ofNullable(fallback)).orElseThrow(() -> Ish.require("handler", "not_registered", name));
  }

  private void serve(long id, String name, String arguments, Cancellation cancel) {
    try {
      if (Ish.library().callbackOnLoop(id, 0) != 2) { // 2: Rust gave it up while this thread started, so its function is not started
        answer(id, route(name).serve(name, Wire.parse(arguments), cancel, id), cancel);
      }
    } catch (Throwable error) {
      fail(id, error);
    } finally {
      pending.remove(id);
      cancel.release();
    }
  }

  private void answer(long id, CompletableFuture<JsonNode> work, Cancellation cancel) throws Exception {
    if (Pending.class.isInstance(work) && !allowAsync) {
      Ish.library().callbackRejectAsync(id);
      if (Running.class.isInstance(work)) {
        work.handle((value, error) -> null).get(); // for the request's __ish_cancel notice
      }
      cancel.release();
      return;
    }
    JsonNode result = work.get();
    cancel.release();
    Ish.library().callbackComplete(id, Wire.text(result == null ? NullNode.getInstance() : result));
  }

  /**
   * Fails the request with the error's report. The error object is kept (the cause of the call's error that names the request) only while
   * Rust may name it: Rust's answer says so (0), and any other answer (a failure its requester answers itself, a request that already
   * ended) drops it.
   */
  private void fail(long id, Throwable thrown) {
    Throwable error = unwrap(thrown);
    failures.put(id, error);
    if (Ish.library().callbackFail(id, Wire.text(Errors.report(error))) != 0) {
      failures.remove(id);
    }
  }

  private static Throwable unwrap(Throwable error) {
    return (error instanceof ExecutionException || error instanceof CompletionException) && error.getCause() != null
        ? unwrap(error.getCause())
        : error;
  }
}
