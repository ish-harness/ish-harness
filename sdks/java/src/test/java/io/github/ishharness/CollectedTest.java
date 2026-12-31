package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertNull;

import io.github.ishharness.types.ModelResponse;
import java.lang.ref.WeakReference;
import java.util.List;
import java.util.function.Consumer;
import org.junit.jupiter.api.Test;

/**
 * Every object that serves host functions is collected when nobody closes it, and its functions are let go: an owned handle is released and
 * Rust's closed notice arrives; a run's functions end with the run.
 */
class CollectedTest {
  /** Makes the object, whose functions hold a marker, and keeps no reference to either. */
  private static WeakReference<Object> dropped(Consumer<Object> open) {
    Object marker = new Object();
    open.accept(marker);
    return new WeakReference<>(marker);
  }

  private static void collected(String name, Consumer<Object> open) throws InterruptedException {
    WeakReference<Object> marker = dropped(open);
    for (int turn = 0; turn < 500 && marker.get() != null; turn++) {
      System.gc();
      Thread.sleep(20);
    }
    assertNull(marker.get(), name + " was never collected");
  }

  private static Tool tool(Object marker) {
    return new Tool("run", "Runs.", "text: string", (arguments, cancellation) -> marker);
  }

  @Test
  void aStoreWithAConnectorThatNobodyClosesIsCollected() throws InterruptedException {
    collected("Persistence", marker -> new Persistence(new PersistenceOptions().withStorage(request -> marker).withStorageClose(() -> marker.hashCode())));
  }

  @Test
  void aSandboxBackendThatNobodyClosesIsCollected() throws InterruptedException {
    collected("SandboxBackend", marker -> new SandboxBackend(new SandboxBackendOptions()
        .withExecute(command -> { throw new IllegalStateException(marker.toString()); })
        .withUploadFiles(upload -> { throw new IllegalStateException(marker.toString()); })
        .withDownloadFiles(download -> { throw new IllegalStateException(marker.toString()); })
        .withClose(session -> marker.hashCode())));
  }

  @Test
  void aFleetThatNobodyClosesIsCollected() throws InterruptedException {
    collected("Fleet", marker -> new Fleet(List.of(new Subagent("worker", "Works.", (arguments, cancellation) -> marker)), new FleetOptions()));
  }

  @Test
  void anHttpServerThatNobodyClosesIsCollected() throws InterruptedException {
    collected("HttpServer", marker -> new HttpServer(List.of(tool(marker)), new HttpServerOptionsInit().withPort(0)));
  }

  @Test
  void aGraphWithANodeThatNobodyClosesIsCollected() throws InterruptedException {
    collected("Graph", marker -> new Graph(new GraphOptions()).addNode("work", (arguments, cancellation) -> marker));
  }

  private static Agent holding(Object marker) {
    return new Agent()
        .withTools(List.of(tool(marker)))
        .withModelHandler((request, sink) -> new ModelResponse().withContent(marker.getClass().getSimpleName()))
        .withOnEvent(event -> marker.hashCode());
  }

  @Test
  void theFunctionsOfAnAgentAreLetGoWithTheAgent() throws InterruptedException {
    collected("Agent", marker -> holding(marker).run("x"));
  }

  @Test
  void anAgentStreamThatNobodyClosesIsCollected() throws InterruptedException {
    collected("AgentStream", marker -> holding(marker).stream("x"));
  }

  @Test
  void anAgentSessionThatNobodyClosesIsCollected() throws InterruptedException {
    collected("AgentSession", marker -> holding(marker).startSession());
  }
}
