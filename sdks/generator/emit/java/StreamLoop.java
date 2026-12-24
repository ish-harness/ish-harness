package io.github.ishharness;

import java.lang.ref.Cleaner;
import java.util.Optional;
import java.util.Spliterator;
import java.util.Spliterators;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.Consumer;
import java.util.function.Supplier;

/**
 * The events of a loop over a stream, one pull each. A for loop does not say that it was left early, so the stream of one that was left before the end
 * is released when the loop's iterator, the only one that refers to this, is garbage collected, also while the program still holds the stream.
 */
final class StreamLoop<T> extends Spliterators.AbstractSpliterator<T> {
  private static final Cleaner CLEANER = Cleaner.create();

  private final Supplier<Optional<T>> pull;
  private final AtomicBoolean ended = new AtomicBoolean();

  /** `pull` answers the next event, or nothing at the end (Rust answers the end again when it is asked again); `stream` is what a loop left early releases. */
  StreamLoop(Supplier<Optional<T>> pull, HandleCell stream) {
    super(Long.MAX_VALUE, Spliterator.ORDERED | Spliterator.NONNULL);
    this.pull = pull;
    CLEANER.register(this, left(ended, stream));
  }

  /** Static: what the cleaner holds must not refer to the loop. */
  private static Runnable left(AtomicBoolean ended, HandleCell stream) {
    return () -> Optional.of(stream).filter(held -> !ended.get()).ifPresent(HandleCell::release);
  }

  @Override
  public boolean tryAdvance(Consumer<? super T> action) {
    pull.get().ifPresentOrElse(action, () -> ended.set(true));
    return !ended.get();
  }
}
