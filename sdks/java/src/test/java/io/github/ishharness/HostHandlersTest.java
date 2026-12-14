package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.Test;

/** HostHandlers: Rust keeps the table's names (host.handlers.add); a blocking call refuses a pending asynchronous handler
 * and handlers run on a thread of their own, as before the table moved to Rust. */
class HostHandlersTest {
  private static A2aMessageSendRequest message(IshClient ish) {
    String handle = ish.a2aCreate().handle();
    ish.a2aEndpointRegister(A2aEndpointRegisterRequest.builder().handle(handle).name("worker").build());
    A2aMessageCreateResponse created = ish.a2aMessageCreate(A2aMessageCreateRequest.builder().handle(handle).sender("c").recipient("worker").action("a").build());
    @SuppressWarnings("unchecked")
    Map<String, Object> sent = IshJson.MAPPER.convertValue(created.message(), Map.class);
    return A2aMessageSendRequest.builder().handle(handle).message(sent).build();
  }

  @Test
  void rustKeepsTheNamesAndTheTableIsReadOnly() {
    HostHandlers table = new HostHandlers(Map.of("b", args -> 1)).add("a", args -> 2).add("b", args -> 3);
    assertEquals(List.of("b", "a"), table.names());
    assertThrows(InvalidArgumentException.class, () -> table.add("", args -> 1));
    assertThrows(InvalidArgumentException.class, () -> new HostHandlers(Map.of("", args -> 1)));
    assertEquals("handler is required", assertThrows(InvalidArgumentException.class, () -> table.add("c", null)).getMessage());
    assertThrows(UnsupportedOperationException.class, () -> table.table().put("c", args -> 1));
    assertEquals(List.of("b", "a"), new HostHandlers(table.table()).names());
  }

  @Test
  void aBlockingCallRefusesAPendingAsyncHandler() throws Exception {
    try (IshClient ish = new IshClient()) {
      HostHandlers handlers = new HostHandlers().addAsync("worker", args -> new CompletableFuture<>().completeOnTimeout(1, 50, java.util.concurrent.TimeUnit.MILLISECONDS));
      assertThrows(AsyncHandlerInSyncCallException.class, () -> ish.a2aMessageSend(message(ish), handlers));
      assertEquals(A2aMessageSendResponseStatus.DISPATCHED, ish.a2aMessageSendAsync(message(ish), handlers).get().status());
    }
  }

  @Test
  void handlersRunOnAThreadOfTheirOwn() {
    try (IshClient ish = new IshClient()) {
      AtomicReference<Thread> ran = new AtomicReference<>();
      HostHandlers handlers = new HostHandlers().add("worker", args -> {
        ran.set(Thread.currentThread());
        return 1;
      });
      assertEquals(A2aMessageSendResponseStatus.DISPATCHED, ish.a2aMessageSend(message(ish), handlers).status());
      assertNotNull(ran.get());
      assertNotSame(Thread.currentThread(), ran.get());
    }
  }
}
