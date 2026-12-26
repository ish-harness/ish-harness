package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.internal.Wire;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.Function;

/**
 * The pulls of one stream: one at a time, in the order they were made, each naming in `after` the last event handed out, which is what Rust needs
 * to answer the event behind it (and the same event again after a pull whose answer reached nobody).
 */
final class PullQueue<T> {
  private final String operation;
  private final HandleCell stream;
  private final Function<JsonNode, T> decode;
  private CompletableFuture<Void> last = CompletableFuture.completedFuture(null);

  PullQueue(String operation, HandleCell stream, Function<JsonNode, T> decode) {
    this.operation = operation;
    this.stream = stream;
    this.decode = decode;
  }

  /** Queues a pull that is over when `mine` completes; the future of the end of the pulls made before it. */
  private synchronized CompletableFuture<Void> enter(CompletableFuture<Void> mine) {
    CompletableFuture<Void> before = last;
    last = CompletableFuture.allOf(before, mine);
    return before;
  }

  private record Answered(JsonNode request, JsonNode answer) {}

  private JsonNode cursor(String action, Answered delivered) {
    ObjectNode command = Wire.object();
    command.put("action", action);
    command.put("stream", stream.id());
    if (delivered != null) {
      command.set("request", delivered.request());
      command.set("answer", delivered.answer());
    }
    return Wire.readEnvelope(io.github.ishharness.internal.Kernel.load().unionVariant("HostStream", Wire.text(command)));
  }

  /** Rust's answer, asked for when earlier pulls finish or cancellation fires. */
  private Answered ask(CompletableFuture<Void> before, Cancellation cancel) {
    CompletableFuture<Void> fired = new CompletableFuture<>();
    Optional<Runnable> unlink = Optional.ofNullable(cancel).map(token -> token.onCancel(() -> fired.complete(null)));
    CompletableFuture.anyOf(before, fired).join();
    unlink.ifPresent(Runnable::run);
    JsonNode request = cursor("request", null);
    return new Answered(request, Ish.call(operation, request, cancel));
  }

  /** Record delivery before decoding, even when decoding fails. */
  private T hand(Answered delivered) {
    cursor("receive", delivered);
    return decode.apply(delivered.answer());
  }

  T next(Cancellation cancel) {
    CompletableFuture<Void> mine = new CompletableFuture<>();
    CompletableFuture<Void> before = enter(mine);
    try {
      return hand(ask(before, cancel));
    } finally {
      mine.complete(null);
    }
  }

  CompletableFuture<T> nextAsync(Cancellation cancel) {
    CompletableFuture<Void> mine = new CompletableFuture<>();
    CompletableFuture<Void> before = enter(mine);
    Cancellation token = new Cancellation();
    Optional<Runnable> unlink = Optional.ofNullable(cancel).map(given -> given.onCancel(token::cancel));
    Pull pull = new Pull(token, mine);
    Ish.async(() -> ask(before, token)).whenComplete((answer, error) -> {
      unlink.ifPresent(Runnable::run);
      pull.finish(answer, error);
    });
    return pull;
  }

  /** The future a caller holds. Whoever completes it first claims it; when that is the caller (`cancel`, `orTimeout`), the call is cancelled and its answer, if one still comes, is not handed out. */
  private final class Pull extends CompletableFuture<T> {
    private final Cancellation token;
    private final CompletableFuture<Void> turn;
    private final AtomicBoolean claimed = new AtomicBoolean();

    Pull(Cancellation token, CompletableFuture<Void> turn) {
      this.token = token;
      this.turn = turn;
    }

    private boolean abandon() {
      boolean first = claimed.compareAndSet(false, true);
      if (first) {
        token.cancel();
        turn.complete(null);
      }
      return first;
    }

    /** The turn ends before the caller is told: a callback of the future may pull again. */
    private void settle(T value, Throwable error) {
      turn.complete(null);
      Optional.ofNullable(error).ifPresentOrElse(super::completeExceptionally, () -> super.complete(value));
    }

    void finish(Answered answer, Throwable error) {
      if (claimed.compareAndSet(false, true)) {
        CompletableFuture<Answered> answered = error == null ? CompletableFuture.completedFuture(answer) : CompletableFuture.failedFuture(error);
        answered.thenApply(PullQueue.this::hand).whenComplete(this::settle);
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
