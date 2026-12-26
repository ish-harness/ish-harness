package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.internal.Kernel;
import io.github.ishharness.internal.Wire;
import java.lang.ref.Cleaner;

/** The core's ownership state for a host handle. */
final class HandleCell implements AutoCloseable {
  private static final Cleaner CLEANER = Cleaner.create();
  private final long key;
  private final String label;
  private final String subject;
  private final Cleaner.Cleanable cleanup;

  private HandleCell(String handle, String label, String subject, boolean borrowed) {
    ObjectNode request = Wire.object();
    request.put("action", "new");
    request.put("handle", handle);
    request.put("owned", !borrowed);
    key = call(request).path("id").longValue();
    this.label = label;
    this.subject = subject;
    cleanup = CLEANER.register(this, new Release(key));
  }

  private static JsonNode call(ObjectNode request) {
    return Wire.readEnvelope(Kernel.load().unionVariant("HostHandle", Wire.text(request)));
  }

  private static ObjectNode action(long key, String action) {
    ObjectNode request = Wire.object();
    request.put("id", key);
    request.put("action", action);
    return request;
  }

  static HandleCell of(String handle, String label) { return of(handle, label, "handle"); }
  static HandleCell borrowed(String handle, String label) { return new HandleCell(handle, label, "handle", true); }
  static HandleCell of(String handle, String label, String subject) { return new HandleCell(handle, label, subject, false); }

  boolean isClosed() { return call(action(key, "read")).path("handle").isNull(); }

  String id() {
    JsonNode handle = call(action(key, "read")).path("handle");
    if (handle.isNull()) throw Ish.require(subject, "closed", label);
    return handle.textValue();
  }

  JsonNode closeAnswer() {
    JsonNode answer = call(action(key, "answer"));
    return answer.isNull() ? null : answer;
  }

  @Override
  public void close() {
    JsonNode handle = call(action(key, "close")).path("handle");
    if (!handle.isNull()) {
      ObjectNode request = action(key, "answered");
      request.set("answer", Ish.closeHandle(handle.textValue()));
      call(request);
    }
  }

  void release() { cleanup.clean(); }

  private record Release(long key) implements Runnable {
    @Override public void run() {
      try {
        JsonNode handle = call(action(key, "dispose")).path("handle");
        if (!handle.isNull()) Ish.releaseHandle(handle.textValue());
      } catch (RuntimeException ignored) {
        // A finalizer never raises.
      }
    }
  }
}
