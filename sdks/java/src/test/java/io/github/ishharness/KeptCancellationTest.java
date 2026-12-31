package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;

import io.github.ishharness.types.AgentRunRequest;
import io.github.ishharness.types.ModelResponse;
import io.github.ishharness.types.SideEffectCapabilityTier;
import io.github.ishharness.types.WalMode;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.Test;

class KeptCancellationTest {
  @Test
  void aRunStartedUnderAFunctionsCancellationEndsAfterTheFunctionReturned() throws Exception {
    Agent agent = new Agent().withModelHandler((request, sink) -> {
      try {
        Thread.sleep(300);
      } catch (InterruptedException interrupted) {
        Thread.currentThread().interrupt();
      }
      return new ModelResponse().withContent("done");
    });
    AtomicReference<CompletableFuture<?>> started = new AtomicReference<>();
    try (Persistence persistence = new Persistence(new PersistenceOptions().withMode(WalMode.MEMORY))) {
      new SideEffect(persistence).execute("intent", "step", "start", SideEffectCapabilityTier.STABLE_IDEMPOTENCY, (arguments, cancellation) -> {
        started.set(agent.runAsync("x", new AgentRunRequest().withCancellation(cancellation)));
        return true;
      });
    }
    assertEquals(false, started.get().handle((response, error) -> error != null).get(30, TimeUnit.SECONDS));
  }
}
