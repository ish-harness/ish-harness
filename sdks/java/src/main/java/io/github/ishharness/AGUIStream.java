package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.Iterator;
import java.util.NoSuchElementException;
import java.util.Objects;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.LinkedBlockingQueue;

/** Host queue adapter for AG-UI events; event validation and SSE encoding stay in Rust. */
public final class AGUIStream implements AutoCloseable {
  private static final Object CLOSED = new Object();
  private final IshClient client;
  private final BlockingQueue<Object> queue = new LinkedBlockingQueue<>();
  private volatile boolean closed;

  /**
   * Creates a host-side event queue using shared Rust validation and encoding.
   *
   * @param client shared runtime client
   */
  public AGUIStream(IshClient client) {
    this.client = Objects.requireNonNull(client, "client");
  }

  /**
   * Validates and queues one event for consumers of this stream.
   *
   * @param eventType event type
   * @param data event payload
   */
  public synchronized void emit(String eventType, JsonNode data) {
    if (closed) throw new IllegalStateException("AG-UI stream is closed");
    queue.add(new AGUIEvent(client, eventType, data));
  }

  public synchronized void close() {
    if (!closed) {
      closed = true;
      queue.add(CLOSED);
    }
  }

  /**
   * Returns a blocking iterable that ends after the stream is closed.
   *
   * @return a blocking iterable of queued events
   */
  public Iterable<AGUIEvent> events() {
    return () ->
        new Iterator<>() {
          private Object next;
          private boolean loaded;

          @Override
          public boolean hasNext() {
            if (!loaded) {
              try {
                next = queue.take();
                loaded = true;
              } catch (InterruptedException error) {
                Thread.currentThread().interrupt();
                throw new IllegalStateException("Interrupted waiting for AG-UI event", error);
              }
              if (next == CLOSED) queue.offer(CLOSED);
            }
            return next != CLOSED;
          }

          @Override
          public AGUIEvent next() {
            if (!hasNext()) throw new NoSuchElementException();
            loaded = false;
            return (AGUIEvent) next;
          }
        };
  }

  /**
   * Returns queued events encoded as server-sent-event records.
   *
   * @return an iterable of SSE-encoded events
   */
  public Iterable<String> sseStream() {
    return () ->
        new Iterator<>() {
          private final Iterator<AGUIEvent> events = AGUIStream.this.events().iterator();

          public boolean hasNext() {
            return events.hasNext();
          }

          public String next() {
            return events.next().toSse();
          }
        };
  }
}
