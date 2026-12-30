package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import io.github.ishharness.errors.IshError;
import io.github.ishharness.internal.Wire;
import io.github.ishharness.types.ModelResponse;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.Optional;
import org.junit.jupiter.api.Test;

/** What a loop does when its pull or its event fails, and what a scope does when its close fails, the same in every SDK. */
class LoopFailureTest {
  static final String UNHEARD = "ish: warning: an error nobody was waiting for";

  private static Agent agent() {
    return new Agent().withModelHandler((request, sink) -> new ModelResponse().withContent("done"));
  }

  private static Field field(String name) throws ReflectiveOperationException {
    Field field = AgentStream.class.getDeclaredField(name);
    field.setAccessible(true);
    return field;
  }

  /** Releases Rust's side of the stream behind the SDK's back: the close the SDK makes of it is then refused. */
  private static void release(String id) {
    Ish.call("handle.close", Wire.object().put("handle", id));
  }

  /** A loop over a stream whose events cannot be decoded. */
  private static void loopOverAnUnreadableEvent(boolean closeFails) throws ReflectiveOperationException {
    try (AgentStream stream = agent().stream("x")) {
      HandleCell cell = (HandleCell) field("stream").get(stream);
      String id = cell.id();
      field("pulls").set(stream, new PullQueue<Optional<StreamEvent>>("agent.stream.advance", cell, data -> {
        if (closeFails) release(id);
        Wire.readEnvelope("{\"ok\":false,\"error\":\"no\",\"code\":\"decode_failed\",\"details\":{}}");
        return Optional.empty();
      }, outcome -> {}));
      IshError error = assertThrows(IshError.class, () -> stream.iterator().next());
      assertEquals("decode_failed", error.getCode());
      assertEquals("stream_closed", assertThrows(IshError.class, stream::result).getCode());
    }
  }

  /** Debug text with no library to load, then a call that needs one. */
  private static void withoutALibrary() {
    String text = new io.github.ishharness.types.McpServerSpec().withName("s").withUrl("http://127.0.0.1/tok-never-printed").toString();
    if (text.contains("tok-never-printed") || !text.contains("<redacted>")) throw new AssertionError(text);
    IshError error = assertThrows(IshError.class, () -> agent().run("x"));
    assertEquals("library_not_found", error.getCode());
  }

  /** A stream released by its id is refused at the loop's turn: stream_closed, no cause. */
  private static void loopOverAReleasedStream() throws ReflectiveOperationException {
    try (AgentStream stream = agent().stream("x")) {
      release(((HandleCell) field("stream").get(stream)).id());
      IshError error = assertThrows(IshError.class, () -> stream.iterator().next());
      assertEquals("stream_closed", error.getCode());
      assertNull(error.getCause());
      assertEquals("stream_closed", assertThrows(IshError.class, stream::result).getCode());
      // closing it says so once; the close at the end of the scope is then a no-op
      assertEquals("stream_closed", assertThrows(IshError.class, stream::close).getCode());
      stream.close();
    }
  }

  /** The child's part: {@code close}, {@code close-fails}, {@code released}, {@code unloaded} or {@code unhidden}. */
  public static void main(String[] args) throws ReflectiveOperationException {
    if (args[0].equals("unloaded")) withoutALibrary();
    else if (args[0].equals("released")) loopOverAReleasedStream();
    else if (args[0].equals("unhidden")) {
      Method redacted = java.util.Arrays.stream(Wire.class.getDeclaredMethods()).filter(method -> method.getName().equals("redacted") && method.getParameterCount() == 2).findFirst().orElseThrow();
      redacted.setAccessible(true);
      if (!"<redacted>".equals(redacted.invoke(null, "NoSuchUnion", "tok-never-printed"))) System.exit(1);
    }
    else if (args[0].startsWith("follow")) StreamFollowTest.child(args[0]);
    else loopOverAnUnreadableEvent(args[0].equals("close-fails"));
  }

  /** What one child JVM writes, which must exit with 0. */
  static String outputOf(String part) throws Exception {
    return outputOf(part, null);
  }

  /** The same, with `fault` made Rust's to fail in the library built for that. */
  static String outputOf(String part, String fault) throws Exception {
    ProcessBuilder builder = new ProcessBuilder(Path.of(System.getProperty("java.home"), "bin", "java").toString(), "--enable-native-access=ALL-UNNAMED",
        "-XX:TieredStopAtLevel=1", "-cp", System.getProperty("java.class.path"), LoopFailureTest.class.getName(), part).redirectErrorStream(true);
    if (fault != null) {
      String hooked = System.getenv("ISH_TEST_HOOK_LIBRARY");
      assertTrue(hooked != null && !hooked.isEmpty(), "ISH_TEST_HOOK_LIBRARY is not set");
      builder.environment().put("ISH_NATIVE_LIBRARY", hooked);
      builder.environment().put("ISH_ABI_FAULT_INJECT", fault);
    }
    Process process = builder.start();
    String output = new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
    assertEquals(0, process.waitFor(), output);
    return output;
  }

  @Test
  void aLoopEventThatCannotBeDecodedIsDecodeFailedAndClosesTheStream() throws Exception {
    assertEquals(0, outputOf("close").split(UNHEARD, -1).length - 1);
  }

  @Test
  void aFailedCloseAfterAnEventThatCannotBeDecodedIsAWarning() throws Exception {
    String output = outputOf("close-fails");
    assertEquals(1, output.split(UNHEARD, -1).length - 1, output);
  }

  @Test
  void aLoopOverAReleasedStreamIsRustsStreamClosedAndNothingElse() throws Exception {
    String output = outputOf("released");
    assertEquals(0, output.split(UNHEARD, -1).length - 1, output);
  }

  @Test
  void withoutALibraryDebugTextIsThePlaceholderAndTheNextCallRaisesTheLoadError() throws Exception {
    ProcessBuilder builder = new ProcessBuilder(Path.of(System.getProperty("java.home"), "bin", "java").toString(), "--enable-native-access=ALL-UNNAMED",
        "-XX:TieredStopAtLevel=1", "-cp", System.getProperty("java.class.path"), LoopFailureTest.class.getName(), "unloaded").redirectErrorStream(true);
    builder.environment().put("ISH_NATIVE_LIBRARY", "/nonexistent/ish");
    Process process = builder.start();
    String output = new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
    assertEquals(0, process.waitFor(), output);
    assertEquals(1, output.split(UNHEARD, -1).length, output);
  }

  @Test
  void aFailedLoopPullCarriesTheClosesFailure() throws Exception {
    try (AgentStream stream = agent().stream("x")) {
      HandleCell cell = (HandleCell) field("stream").get(stream);
      // An operation Rust does not have, and a cell nobody holds: the pull fails, and so does the close of it.
      PullQueue<Object> pulls = new PullQueue<>("no.such.operation", cell, data -> data, outcome -> {});
      Method enter = PullQueue.class.getDeclaredMethod("enter");
      enter.setAccessible(true);
      Object turn = enter.invoke(pulls);
      Method ask = PullQueue.class.getDeclaredMethod("ask", turn.getClass(), Cancellation.class, boolean.class);
      ask.setAccessible(true);
      Field key = HandleCell.class.getDeclaredField("key");
      key.setAccessible(true);
      long held = key.getLong(cell);
      key.setLong(cell, 1L << 52); // the pull names this cell, after its turn was taken under the real one
      var refused = assertThrows(InvocationTargetException.class, () -> ask.invoke(pulls, turn, null, true));
      key.setLong(cell, held);
      Method leave = turn.getClass().getDeclaredMethod("leave");
      leave.setAccessible(true);
      leave.invoke(turn);
      IshError error = (IshError) refused.getCause();
      assertEquals("invalid_argument", error.getCode());
      assertTrue(error.getCause().getMessage().contains("unknown handle cell"), String.valueOf(error.getCause()));
    }
  }

  @Test
  void aCloseThatFailsOnLeavingABlockIsSuppressedByWhatTheBlockThrew() {
    var thrown = assertThrows(IllegalArgumentException.class, () -> {
      try (var store = new Persistence(new PersistenceOptions().withStorage(request -> null)
          .withStorageClose(() -> { throw new IllegalStateException("disk close failed"); }))) {
        throw new IllegalArgumentException("the body failed");
      }
    });
    assertEquals("disk close failed", thrown.getSuppressed()[0].getMessage());
  }
}
