package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.internal.Errors;
import io.github.ishharness.internal.Wire;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.Consumer;
import java.util.function.Function;

/**
 * The pulls of one stream: one at a time, in the order they were made, each naming in `after` the last event handed out, which is what Rust needs
 * to answer the event behind it (and the same event again after a pull whose answer reached nobody).
 */
final class PullQueue<T> {
  private final String operation;
  private final HandleCell stream;
  private final Function<JsonNode, T> decode;
  private final Consumer<String> follow;

  /** `follow` does what Rust says follows an outcome of the stream: its end, and the failure of a loop's pull. */
  PullQueue(String operation, HandleCell stream, Function<JsonNode, T> decode, Consumer<String> follow) {
    this.operation = operation;
    this.stream = stream;
    this.decode = decode;
    this.follow = follow;
  }

  private record Turn(String stream, long ticket, boolean ready) {
    void leave() { cursor("leave", stream, ticket); }
  }

  private Turn enter() {
    String id = stream.id();
    var turn = cursor("enter", id, 0);
    return new Turn(id, turn.path("ticket").longValue(), turn.path("ready").booleanValue());
  }

  private static JsonNode cursor(String action, String stream, long ticket) {
    return cursor(Wire.object().put("action", action).put("stream", stream).put("ticket", ticket));
  }

  private static JsonNode cursor(ObjectNode command) {
    return Wire.readEnvelope(io.github.ishharness.internal.Kernel.load().unionVariant("HostStream", Wire.text(command)));
  }

  /** One call: Rust waits for its turn and asks for the event behind the last one. An answer nobody takes (a future completed by its caller) is not received, and the next pull takes its event. */
  private JsonNode ask(Turn turn, Cancellation cancel, boolean looping) {
    var pull = Wire.object().put("stream", turn.stream()).put("ticket", turn.ticket()).put("operation", operation).put("receipt", "host");
    if (looping) pull.put("cell", stream.key()); // a loop's pull names the handle: its failure closes it
    // A pull with nothing to cancel or wait for is made on this thread, as a plain call is.
    try { return cancel == null && turn.ready() ? Wire.readEnvelope(Ish.library().hostStreamWait(Wire.text(pull)))
        : Calls.run("ish_ffi_host_stream_wait", pull, new Session(java.util.Map.of(), null, false, java.util.List.of()), cancel, 0); }
    finally { java.lang.ref.Reference.reachabilityFence(stream); } // the cleaner must not release the handle before Rust pins it
  }

  /** Record delivery before decoding, even when decoding fails. A loop whose event cannot be decoded raises that error; Rust closes its stream. */
  private T hand(JsonNode asked, boolean looping) {
    // Rust's receipt names the event, and none at the end of the stream.
    var delivered = Wire.readEnvelope(io.github.ishharness.internal.Kernel.load().unionVariant("HostStream", Wire.text(asked.get("receive"))));
    T value;
    try { value = decode.apply(delivered); }
    catch (Throwable error) { if (looping) cursor(Wire.object().put("action", "undecoded").put("cell", stream.key())); throw error; }
    if (Optional.empty().equals(value)) follow.accept("end");
    return value;
  }

  /** A loop's pull failed, and Rust closed the stream with it: what follows is done, and its failure is a warning beside the pull's. */
  private void failed(boolean looping) { if (looping) Errors.unheard(() -> follow.accept("iteration_error")); }

  T next(Cancellation cancel, boolean looping) {
    Turn turn = enter();
    try {
      return hand(ask(turn, cancel, looping), looping);
    } catch (Throwable error) { failed(looping); throw error;
    } finally {
      turn.leave();
    }
  }

  CompletableFuture<T> nextAsync(Cancellation cancel, boolean looping) {
    Turn turn;
    try {
      turn = enter();
    } catch (RuntimeException refused) {
      return CompletableFuture.failedFuture(refused);
    }
    Cancellation token = cancel == null ? new Cancellation() : new Cancellation(cancel.tokenId());
    Pull pull = new Pull(token, turn, looping);
    Ish.async(() -> ask(turn, token, looping)).whenComplete(pull::finish);
    return pull;
  }

  /** The future a caller holds. Whoever completes it first claims it; when that is the caller (`cancel`, `orTimeout`), the call is cancelled and its answer, if one still comes, is not handed out. */
  private final class Pull extends CompletableFuture<T> {
    private final Cancellation token;
    private final Turn turn;
    private final boolean looping;
    private final AtomicBoolean claimed = new AtomicBoolean();

    Pull(Cancellation token, Turn turn, boolean looping) {
      this.token = token;
      this.turn = turn;
      this.looping = looping;
    }

    private boolean abandon() {
      boolean first = claimed.compareAndSet(false, true);
      if (first) token.cancel();
      return first;
    }

    /** The turn ends before the caller is told: a callback of the future may pull again. */
    private void settle(T value, Throwable error) {
      turn.leave();
      if (error != null) failed(looping);
      Optional.ofNullable(error).map(Session::unwrap).ifPresentOrElse(super::completeExceptionally, () -> super.complete(value)); // the stage wraps what failed
    }

    void finish(JsonNode answer, Throwable error) {
      if (claimed.compareAndSet(false, true)) {
        CompletableFuture<JsonNode> answered = error == null ? CompletableFuture.completedFuture(answer) : CompletableFuture.failedFuture(error);
        answered.thenApply(asked -> hand(asked, looping)).whenComplete(this::settle);
      } else {
        turn.leave();
      }
    }

    @Override
    public <U> CompletableFuture<U> newIncompleteFuture() {
      return new CompletableFuture<>();
    }

    @Override
    public boolean complete(T value) {
      return abandon() && super.complete(value);
    }

    @Override
    public boolean completeExceptionally(Throwable error) {
      return abandon() && super.completeExceptionally(error);
    }

    @Override
    public boolean cancel(boolean mayInterruptIfRunning) {
      return abandon() ? super.cancel(mayInterruptIfRunning) : isCancelled();
    }
  }
}
