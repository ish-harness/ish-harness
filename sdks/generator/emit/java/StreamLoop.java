package io.github.ishharness;

import java.lang.ref.Cleaner;
import java.util.Iterator;
import java.util.NoSuchElementException;
import java.util.Optional;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.Supplier;

/**
 * The iterator of a loop over a stream. A for loop does not say that it was left early, so the stream of one that was left before the end is released
 * when this iterator is garbage collected, also while the program still holds the stream.
 */
final class StreamLoop<T> implements Iterator<T> {
  private static final Cleaner CLEANER = Cleaner.create();

  private final Supplier<Optional<T>> pull;
  private final AtomicBoolean ended = new AtomicBoolean();
  private Optional<T> ahead = Optional.empty();

  /** `pull` answers the next event, or nothing at the end; `stream` is what a loop left early releases. */
  StreamLoop(Supplier<Optional<T>> pull, HandleCell stream) {
    this.pull = pull;
    CLEANER.register(this, left(ended, stream));
  }

  /** Static: what the cleaner holds must not refer to the iterator. */
  private static Runnable left(AtomicBoolean ended, HandleCell stream) {
    return () -> {
      if (!ended.get()) {
        stream.release();
      }
    };
  }

  @Override
  public boolean hasNext() {
    if (ahead.isEmpty() && !ended.get()) {
      ahead = pull.get();
      ended.set(ahead.isEmpty());
    }
    return ahead.isPresent();
  }

  @Override
  public T next() {
    if (!hasNext()) {
      throw new NoSuchElementException();
    }
    T event = ahead.get();
    ahead = Optional.empty();
    return event;
  }
}
