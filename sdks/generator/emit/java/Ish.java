package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.NullNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.errors.IshError;
import io.github.ishharness.internal.Errors;
import io.github.ishharness.internal.HostErrors;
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
    return CompletableFuture.supplyAsync(work, WORKERS);
  }

  /**
   * An asynchronous call under a Cancellation of its own, cancelled by `cancel` (when given) and by cancelling the returned future: cancelling
   * the future cancels this call only, never `cancel`, which other calls may share.
   */
  static <R> CompletableFuture<R> async(Cancellation cancel, Function<Cancellation, R> work) {
    Cancellation token = new Cancellation();
    Runnable unlink = cancel == null ? () -> {} : cancel.onCancel(token::cancel);
    BridgedFuture<R> bridged = new BridgedFuture<>(token);
    CompletableFuture.supplyAsync(() -> work.apply(token), WORKERS).whenComplete((value, error) -> {
      unlink.run();
      bridged.finish(value, error);
    });
    return bridged;
  }

  /** The future of an asynchronous call: cancelling it cancels the call's own Cancellation. */
  private static final class BridgedFuture<R> extends CompletableFuture<R> {
    private final Cancellation cancellation;

    BridgedFuture(Cancellation cancellation) {
      this.cancellation = cancellation;
    }

    void finish(R value, Throwable error) {
      Optional.ofNullable(error).ifPresentOrElse(this::completeExceptionally, () -> complete(value));
    }

    /** Cancels the call only when this cancels the future: a future that already completed leaves its Cancellation alone. */
    @Override
    public boolean cancel(boolean mayInterruptIfRunning) {
      boolean cancelled = super.cancel(mayInterruptIfRunning);
      Optional.of(cancelled).filter(first -> first).ifPresent(first -> cancellation.cancel());
      return cancelled;
    }
  }

  /** Rust's own error for a state the host found (handle closed, handler not registered, ...), built by `host.state.require`. */
  static IshError require(String subject, String state, String name) {
    ObjectNode payload = Wire.object();
    payload.put("subject", subject);
    payload.put("state", state);
    Optional.ofNullable(name).ifPresent(given -> payload.put("name", given));
    try {
      Wire.readEnvelope(library().call("host.state.require", Wire.text(payload)));
    } catch (IshError error) {
      return error;
    }
    Map<String, JsonNode> found = Map.of("subject", Wire.str(subject), "state", Wire.str(state));
    return HostErrors.raise("state_unexpected", found, null);
  }

  /** Releases a handle (`handle.close`). */
  static JsonNode closeHandle(String id) {
    ObjectNode payload = Wire.object();
    payload.put("handle", id);
    return Wire.readEnvelope(library().call("handle.close", Wire.text(payload)));
  }

  /** Tells Rust the SDK no longer refers to a handle (the finalizer's `%%HANDLE_RELEASE_OPERATION%%`): Rust closes it unless the core still uses it. */
  static void releaseHandle(String id) {
    ObjectNode payload = Wire.object();
    payload.put("handle", id);
    Wire.readEnvelope(library().call("%%HANDLE_RELEASE_OPERATION%%", Wire.text(payload)));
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
    ObjectNode payload = Wire.object();
    payload.put("operation", operation);
    payload.set("payload", Wire.body(request));
    return Calls.run("ish_ffi_call", payload, new Session(Map.of(), null, false, List.of()), cancel, 0);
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
