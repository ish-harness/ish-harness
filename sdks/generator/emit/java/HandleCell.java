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

  private HandleCell(String handle, String label, String subject, boolean borrowed, JsonNode answer) {
    ObjectNode request = Wire.object();
    request.put("action", "new");
    request.put("handle", handle);
    request.put("owned", !borrowed);
    request.set("response", answer);
    key = call(request).path("id").longValue();
    this.label = label;
    this.subject = subject;
    cleanup = CLEANER.register(this, new Release(key));
  }

  private static JsonNode call(ObjectNode request) {
    return Wire.readEnvelope(Kernel.load().unionVariant("HostHandle", Wire.text(request)));
  }

  /** A command about this cell's handle: the cleaner cannot release the handle before Rust answered. */
  private JsonNode send(ObjectNode request) {
    try {
      return call(request);
    } finally {
      java.lang.ref.Reference.reachabilityFence(this);
    }
  }

  private static ObjectNode action(long key, String action) {
    ObjectNode request = Wire.object();
    request.put("id", key);
    request.put("action", action);
    return request;
  }

  static HandleCell of(String handle, String label) { return of(handle, label, "handle"); }
  static HandleCell borrowed(String handle, String label) { return new HandleCell(handle, label, "handle", true, null); }
  /** The cell of a handle with the answer that made it: Rust keeps it, and `member` reads from it. */
  static HandleCell answered(String handle, String label, JsonNode answer) { return new HandleCell(handle, label, "handle", false, answer); }
  static HandleCell of(String handle, String label, String subject) { return new HandleCell(handle, label, subject, false, null); }

  /** A member of the answer that made the handle (null when it holds none); a closed handle refuses it. */
  JsonNode member(String field) {
    id();
    JsonNode value = send(action(key, "member").put("field", field));
    return value.isNull() ? null : value;
  }

  /** The cell Rust holds the handle in (a loop's pull names it). */
  long key() { return key; }

  private JsonNode handle() { return send(action(key, "read")).path("handle"); }

  /** Stops a subscription to the stream at once; whether the caller closes the stream (the first cancellation of one that had not ended). */
  boolean cancel() {
    ObjectNode command = Wire.object().put("action", "cancel");
    command.set("stream", handle());
    try {
      return Wire.readEnvelope(Kernel.load().unionVariant("HostStream", Wire.text(command))).path("close").booleanValue();
    } finally {
      java.lang.ref.Reference.reachabilityFence(this);
    }
  }

  /** A subscriber of the stream this holds (of no stream once it is closed): Rust counts its demand under the id answered. */
  long subscription() {
    ObjectNode command = Wire.object().put("action", "subscribe");
    command.set("stream", handle());
    try {
      return Wire.readEnvelope(Kernel.load().unionVariant("HostStream", Wire.text(command))).path("subscription").longValue();
    } finally {
      java.lang.ref.Reference.reachabilityFence(this);
    }
  }

  String id() {
    return send(action(key, "read").put("subject", subject).put("name", label)).path("handle").textValue();
  }

  JsonNode closeAnswer() {
    JsonNode answer = send(action(key, "answer"));
    return answer.isNull() ? null : answer;
  }

  @Override
  public void close() {
    Wire.readEnvelope(send(action(key, "close_native")).textValue());
  }

  void release() { cleanup.clean(); }

  private record Release(long key) implements Runnable {
    @Override public void run() {
      io.github.ishharness.internal.Errors.unheard(() -> call(action(key, "dispose_native")));
    }
  }
}
