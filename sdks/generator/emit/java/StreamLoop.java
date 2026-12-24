package io.github.ishharness;

import java.util.Optional;
import java.util.Spliterator;
import java.util.Spliterators;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.Consumer;
import java.util.function.Supplier;

/**
 * The events of a loop over a stream, one pull each. A for loop does not say that it was left early and the language has no hook for it, so leaving one
 * releases nothing: the stream stays usable for as long as the program holds it, until it is closed or collected.
 */
final class StreamLoop<T> extends Spliterators.AbstractSpliterator<T> {
  private final Supplier<Optional<T>> pull;
  private final AtomicBoolean ended = new AtomicBoolean();

  /** `pull` answers the next event, or nothing at the end (Rust answers the end again when it is asked again). */
  StreamLoop(Supplier<Optional<T>> pull) {
    super(Long.MAX_VALUE, Spliterator.ORDERED | Spliterator.NONNULL);
    this.pull = pull;
  }

  @Override
  public boolean tryAdvance(Consumer<? super T> action) {
    pull.get().ifPresentOrElse(action, () -> ended.set(true));
    return !ended.get();
  }
}
