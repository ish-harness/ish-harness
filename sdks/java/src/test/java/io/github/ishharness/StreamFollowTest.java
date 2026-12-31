package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import io.github.ishharness.errors.IshError;
import com.fasterxml.jackson.databind.ObjectMapper;
import io.github.ishharness.internal.Wire;
import io.github.ishharness.types.ModelResponse;
import io.github.ishharness.types.ToolCall;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.function.Consumer;
import org.junit.jupiter.api.Test;

/** A session does what Rust says follows each outcome of its stream: what it kept for a failed handler goes with a result or a close,
 * not with a failed pull. A follow that fails is raised only when nothing else failed, the same in every SDK. */
class StreamFollowTest {
  private static final String FAULT = "union.StreamDisposition";

  private static AgentStream good() {
    return new Agent().withModelHandler((request, sink) -> new ModelResponse().withContent("done")).stream("x");
  }

  private static Object field(AgentStream stream, String name) throws ReflectiveOperationException {
    Field field = AgentStream.class.getDeclaredField(name);
    field.setAccessible(true);
    return field.get(stream);
  }

  @SuppressWarnings("unchecked")
  private static Map<Long, Throwable> failures(AgentStream stream) throws ReflectiveOperationException {
    var failures = Session.class.getDeclaredField("failures");
    failures.setAccessible(true);
    return (Map<Long, Throwable>) failures.get(field(stream, "session"));
  }

  private static int kept(AgentStream stream) throws ReflectiveOperationException {
    return failures(stream).size();
  }

  /** A stream whose session keeps one handler's error. */
  private static AgentStream keeping() throws ReflectiveOperationException {
    var stream = good();
    failures(stream).put(1L << 40, new IllegalStateException("kept by the host"));
    return stream;
  }

  @Test
  void aCloseForgetsWhatTheSessionKept() throws ReflectiveOperationException {
    var stream = new Agent().withModelHandler((request, sink) -> {
      throw new IllegalStateException("the model is down");
    }).stream("x");
    for (var ignored : stream) {
      // a failed run ends the loop; its result reports the failure
    }
    assertTrue(kept(stream) > 0, "the failed handler's error is kept for the result");
    stream.close();
    assertEquals(0, kept(stream));
  }

  @Test
  void aResultForgetsWhatTheSessionKept() throws ReflectiveOperationException {
    try (var stream = keeping()) {
      for (var ignored : stream) {
        // to the end
      }
      assertEquals(1, kept(stream), "kept at the end of the stream");
      stream.result();
      assertEquals(0, kept(stream), "kept after the result");
    }
  }

  @Test
  void aFailedLoopPullKeepsWhatTheSessionKept() throws ReflectiveOperationException {
    try (var stream = keeping()) {
      Method follow = AgentStream.class.getDeclaredMethod("follow", String.class);
      follow.setAccessible(true);
      Consumer<String> outcome = name -> {
        try {
          follow.invoke(stream, name);
        } catch (IllegalAccessException | InvocationTargetException failed) {
          throw new AssertionError(failed);
        }
      };
      Field pulls = AgentStream.class.getDeclaredField("pulls");
      pulls.setAccessible(true);
      pulls.set(stream, new PullQueue<Optional<StreamEvent>>("agent.stream.advance", (HandleCell) field(stream, "stream"), data -> {
        Wire.readEnvelope("{\"ok\":false,\"error\":\"no\",\"code\":\"decode_failed\",\"details\":{}}");
        return Optional.empty();
      }, outcome));
      assertEquals("decode_failed", assertThrows(IshError.class, () -> stream.iterator().next()).getCode());
      assertEquals(1, kept(stream), "kept after the failed pull");
    }
  }

  @Test
  void leavingABlockEarlyForgetsWhatTheSessionKept() throws ReflectiveOperationException {
    var stream = keeping();
    try (stream) {
      for (var ignored : stream) {
        break;
      }
    }
    assertEquals(0, kept(stream), "kept after the block was left");
  }

  @Test
  void aToolHandlerClosesTheStreamItsLoopReads() throws Exception {
    var held = new CompletableFuture<AgentStream>();
    Tool echo = new Tool("echo", "Echo", "text: string", (args, cancel) -> {
      held.join().close();
      return "closed";
    });
    int[] turns = {0};
    var stream = new Agent().withTools(List.of(echo)).withModelHandler((request, chunks) -> {
      if (turns[0]++ == 0) {
        var arguments = new ObjectMapper().createObjectNode().put("text", "hi");
        return new ModelResponse().withToolCalls(List.of(new ToolCall().withId("call_1").withName("echo").withArguments(arguments)));
      }
      return new ModelResponse().withContent("done");
    }).stream("x");
    var pulled = onItsOwnThread(() -> {
      try {
        stream.forEach(event -> {});
      } catch (IshError error) {
        assertEquals("stream_closed", error.getCode());
      }
    });
    held.complete(stream);
    pulled.get(60, TimeUnit.SECONDS);
    assertEquals("stream_closed", assertThrows(IshError.class, stream::result).getCode());
  }

  @Test
  void closeReturnsWhileAToolCallbackStillWaits() throws Exception {
    var started = new CountDownLatch(1);
    var release = new CountDownLatch(1);
    var answered = new CountDownLatch(1);
    Tool echo = new Tool("echo", "Echo", "text: string", (args, cancel) -> {
      started.countDown();
      try {
        release.await(60, TimeUnit.SECONDS);
      } catch (InterruptedException interrupted) {
        throw new IllegalStateException(interrupted);
      }
      answered.countDown();
      return "late";
    });
    int[] turns = {0};
    var stream = new Agent().withTools(List.of(echo)).withModelHandler((request, chunks) -> {
      if (turns[0]++ == 0) {
        var arguments = new ObjectMapper().createObjectNode().put("text", "hi");
        return new ModelResponse().withToolCalls(List.of(new ToolCall().withId("call_1").withName("echo").withArguments(arguments)));
      }
      return new ModelResponse().withContent("done");
    }).stream("x");
    var pulled = onItsOwnThread(() -> {
      try {
        for (var ignored : stream) {
          // to the end
        }
      } catch (IshError closed) {
        // the close ended the pull
      }
    });
    try {
      assertTrue(started.await(30, TimeUnit.SECONDS), "the tool was not called");
      onItsOwnThread(stream::close).get(10, TimeUnit.SECONDS); // close waits for no callback
    } finally {
      release.countDown();
    }
    assertTrue(answered.await(30, TimeUnit.SECONDS));
    pulled.get(30, TimeUnit.SECONDS);
    assertEquals("stream_closed", assertThrows(IshError.class, stream::result).getCode());
  }

  /** Runs `work` on a thread of its own: a pull or a close that blocks must not hold a worker of the common pool, which may have one. */
  private static CompletableFuture<Void> onItsOwnThread(Runnable work) {
    return CompletableFuture.runAsync(work, task -> new Thread(task).start());
  }

  /** The child's part of the three tests below, in a process where Rust fails the question of what follows. */
  static void child(String part) throws ReflectiveOperationException {
    var stream = good(); // not in a try block: a second close would ask, and warn, again
    if (part.equals("follow-pull")) {
      IshError failed = assertThrows(IshError.class, () -> stream.iterator().next());
      assertTrue(failed.getMessage().contains("agent.stream.advance"), failed.getMessage());
      return;
    }
    if (part.equals("follow-close")) Ish.call("handle.close", Wire.object().put("handle", ((HandleCell) field(stream, "stream")).id()));
    IshError error = assertThrows(IshError.class, stream::close);
    if (part.equals("follow-close")) assertEquals("stream_closed", error.getCode());
    else assertTrue(error.getMessage().contains(FAULT), error.getMessage());
  }

  private static int warnings(String part, String fault) throws Exception {
    return LoopFailureTest.outputOf(part, fault).split(LoopFailureTest.UNHEARD, -1).length - 1;
  }

  @Test
  void aFailedFollowOfACloseIsRaised() throws Exception {
    assertEquals(0, warnings("follow", FAULT));
  }

  @Test
  void aFailedFollowBesideAFailedCloseIsAWarning() throws Exception {
    assertEquals(1, warnings("follow-close", FAULT));
  }

  @Test
  void aFailedFollowBesideAFailedPullIsAWarning() throws Exception {
    assertTrue(warnings("follow-pull", "agent.stream.advance," + FAULT) > 0, "no warning of the failed follow");
  }
}
