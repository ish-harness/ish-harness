package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.NullNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.errors.IshError;
import io.github.ishharness.internal.Errors;
import io.github.ishharness.internal.Wire;
import io.github.ishharness.internal.Kernel;
import io.github.ishharness.internal.Native;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.function.Function;
import java.util.function.Supplier;

/** The process-wide plumbing every class shares: the native library (loaded on first use, no client or options object), the worker pool of the asynchronous forms and the calls that reach Rust. */
final class Ish {
  private static final ExecutorService WORKERS = Executors.newCachedThreadPool(Thread.ofPlatform().daemon().factory());

  private Ish() {}

  /** The native library, loaded and ABI-checked on first use. */
  static Native library() {
    return Kernel.load();
  }

  static <R> CompletableFuture<R> async(Supplier<R> work) {
    return deliver(new CompletableFuture<>(), work);
  }

  /** Completes `future` with what `work` gives on a worker. An object made for a cancelled future is closed there: no caller holds it. */
  private static <R> CompletableFuture<R> deliver(CompletableFuture<R> future, Supplier<R> work) {
    CompletableFuture.supplyAsync(work, WORKERS).whenComplete((value, error) -> Optional.ofNullable(error).ifPresentOrElse(future::completeExceptionally, () -> {
      if (!future.complete(value) && value instanceof AutoCloseable made) try (made) { } catch (Exception failed) { Errors.unheard(failed); }
    }));
    return future;
  }

  /** An asynchronous call under a Cancellation of its own, cancelled by `cancel` (when given) and by cancelling the returned future, which never cancels `cancel`: other calls may share it. */
  static <R> CompletableFuture<R> async(Cancellation cancel, Function<Cancellation, R> work) {
    Cancellation token = cancel == null ? new Cancellation() : new Cancellation(cancel.tokenId()); // Rust's child token: cancelled with `cancel`, not the other way
    return deliver(new CompletableFuture<>() {
      /** Cancels the call only when this cancels the future: a future that already completed leaves its Cancellation alone. */
      @Override
      public boolean cancel(boolean mayInterruptIfRunning) {
        boolean cancelled = super.cancel(mayInterruptIfRunning);
        Optional.of(cancelled).filter(first -> first).ifPresent(first -> token.cancel());
        return cancelled;
      }
    }, () -> work.apply(token));
  }

  /** One operation: the request as JSON in, the data of Rust's answer out. */
  static JsonNode call(String operation, JsonNode request) {
    return Wire.readEnvelope(library().call(operation, Wire.text(request)));
  }

  /** A cancellable operation: through `ish_ffi_call` as a completion entry, so that the cancellation's native token reaches Rust. */
  static JsonNode call(String operation, JsonNode request, Cancellation cancel) {
    if (cancel == null) {
      return call(operation, request);
    }
    return Calls.run("ish_ffi_call", Calls.envelope(operation, Wire.body(request), null), new Session(Map.of(), null, false, List.of()), cancel, 0);
  }

  /** Rust's layering of requests (`agent.request.layer`): later layers override members present in them; a null layer is empty. */
  static JsonNode layer(JsonNode... layers) {
    ObjectNode payload = Wire.object();
    ArrayNode list = payload.putArray("layers");
    for (JsonNode layer : layers) {
      list.add(layer == null ? NullNode.getInstance() : layer);
    }
    return call("agent.request.layer", payload).path("request");
  }
}
