// The kernel (this file and Cancellation.java) is the only hand-written code in the generated Java SDK.
//
// It carries bytes across the C ABI (call), runs Rust's completion entry points with host handlers (session: every request
// is served on its own thread under its own Cancellation, which Rust's `__ish_cancel` notice and the call's Cancellation
// cancel, interrupting that thread) and turns a Cancellation into a native cancellation token. A failed request is reported
// to Rust as the text of `report` (the generated failure report). It knows nothing about operations, payload shapes or
// results. sdks/generator/check_generated.py caps its size and rejects operation names.
package io.github.ishharness;

import java.lang.foreign.MemorySegment;
import java.nio.charset.StandardCharsets;
import java.util.*;
import java.util.concurrent.*;
import java.util.concurrent.atomic.AtomicLong;
import java.util.function.Function;

/** Owns a loaded library. Package-private: only the generated code uses it. */
final class Kernel implements AutoCloseable {
  /** One completion entry point call: the session id (Rust's user data) and the native token (NULL without a Cancellation). */
  @FunctionalInterface public interface Native { byte[] call(long session, MemorySegment token); }

  /** The failure report of a handler exception (installed by the generated code; the message until then). */
  public static volatile Function<Throwable, String> report = error -> String.valueOf(error.getMessage());

  /** The raw response, the session's handler failures by request id, and release, which ends a retained session (idempotent). */
  public record Outcome(byte[] raw, Map<Long, Throwable> failures, Runnable release) {
    /** The handler exception kept under a request id (this call's or a live retained session's, which keeps it: a
     * failure can be named again by a call that failed because of a call it made), or null. */
    public Throwable failure(long id) {
      Throwable found = failures.remove(id);
      for (Session session : SESSIONS.values()) if (found == null) found = session.failures.get(id);
      return found;
    }
  }

  private record Session(NativeLib lib, Map<String, Callbacks.Handler> handlers, Map<Long, Throwable> failures, Map<Long, Cancellation> pending) {}

  // User data handed to Rust is an id into this table, not a raw pointer: a stale or forged id is looked up safely.
  private static final Map<Long, Session> SESSIONS = new ConcurrentHashMap<>();
  private static final AtomicLong NEXT = new AtomicLong();
  private static final com.fasterxml.jackson.databind.ObjectMapper MAPPER = new com.fasterxml.jackson.databind.ObjectMapper();

  static {
    NativeLib.notify = Kernel::notify;
  }

  // The partial-output sink (ish_ffi_callback_chunk) of the request the calling handler thread serves, null outside one.
  private static final ThreadLocal<java.util.function.Consumer<String>> CHUNKS = new ThreadLocal<>();

  static java.util.function.Consumer<String> chunks() {
    return CHUNKS.get();
  }

  private volatile boolean closed;
  /** The generated FFM layer. Callers must go through call or session. */
  public final NativeLib lib;

  /** A client of the process's library, which NativeLocator finds, loads and checks on first use. */
  public Kernel(String path) {
    lib = NativeLocator.load(path);
  }

  /** Closes this client; later calls fail. The library stays loaded (the Rust runtime owns threads that outlive any client). */
  @Override
  public void close() {
    closed = true;
  }

  private void open() {
    if (closed) throw new IllegalStateException("ISH library is closed");
  }

  /** The one bridge to Rust: operation name and UTF-8 JSON payload in, UTF-8 JSON envelope out. */
  public byte[] call(byte[] operation, byte[] payload) {
    open();
    return lib.call(operation, payload);
  }

  /** Runs one completion entry point on this thread. handlers serve its requests by name ("*": any other name); cancellation
   * (may be null) cancels its native token. The session ends when the call returns (its pending requests are cancelled), or,
   * when retained, at Rust's `*_closed` notice, which first runs the handler of that name if there is one. A retained call
   * that Rust refused retains nothing: release the outcome then. */
  public Outcome session(Map<String, Callbacks.Handler> handlers, Cancellation cancellation, boolean retained, Native call) {
    open();
    long id = NEXT.incrementAndGet();
    Session session = new Session(lib, handlers, new ConcurrentHashMap<>(), new ConcurrentHashMap<>());
    SESSIONS.put(id, session);
    Runnable release = () -> {
      if (SESSIONS.remove(id) != null) session.pending.values().forEach(Cancellation::cancel);
    };
    MemorySegment token = cancellation == null ? MemorySegment.NULL : lib.cancellationTokenNew();
    if (cancellation != null && token.address() == 0) throw new IllegalStateException("Could not allocate a native cancellation token.");
    // Rust checks token handles: a cancel that races the free below is harmless.
    Runnable unregister = cancellation == null ? () -> {} : cancellation.register(() -> lib.cancellationTokenCancel(token));
    boolean returned = false;
    try {
      Outcome outcome = new Outcome(call.call(id, token), session.failures, release);
      returned = true;
      return outcome;
    } finally {
      unregister.run();
      if (cancellation != null) lib.cancellationTokenFree(token);
      if (!retained || !returned) release.run();
    }
  }

  // Every completion notification lands here, on a Rust thread that must not block: id 0 is a notice (`__ish_cancel` {id}
  // abandons a request, `*_closed` ends a retained session), any other id a request served on a new thread whose failure is
  // kept under the request id (the callback id Rust names) and reported with ish_ffi_callback_fail, or, for a handler that
// answered a blocking call with a pending stage (AsyncHandlerInSyncCallException), with ish_ffi_callback_reject_async.
  private static void notify(long user, long id, String name, String args) throws Exception {
    Session session = SESSIONS.get(user);
    if (session == null) return;
    if (id == 0 && name.equals("__ish_cancel")) session.pending.getOrDefault(MAPPER.readTree(args).path("id").asLong(), new Cancellation()).cancel();
    if (id == 0 && name.endsWith("_closed") && SESSIONS.remove(user) != null && session.handlers.containsKey(name))
      session.handlers.get(name).handle(name, args, new Cancellation());
    if (id == 0) return;
    Cancellation request = new Cancellation();
    session.pending.put(id, request);
    Thread.ofPlatform().daemon().start(() -> {
      Runnable interrupt = request.register(Thread.currentThread()::interrupt);
      CHUNKS.set(text -> session.lib.callbackChunk(text.getBytes(StandardCharsets.UTF_8), id));
      try {
        Callbacks.Handler handler = session.handlers.getOrDefault(name, session.handlers.get("*"));
        if (handler == null) throw new IllegalStateException("no host handler for " + name);
        String out = handler.handle(name, args, request);
        session.lib.callbackComplete((out == null ? "null" : out).getBytes(StandardCharsets.UTF_8), id);
      } catch (Throwable error) {
        session.failures.put(id, error);
        if (error instanceof AsyncHandlerInSyncCallException) session.lib.callbackRejectAsync(id); // Rust's code and message
        else session.lib.callbackFail(report.apply(error).getBytes(StandardCharsets.UTF_8), id);
      } finally {
        interrupt.run();
        session.pending.remove(id);
      }
    });
  }
}
