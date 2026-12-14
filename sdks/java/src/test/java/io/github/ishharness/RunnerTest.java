package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import java.util.Map;
import org.junit.jupiter.api.Test;

/** A Runner runs agent.run with its typed options under the run's own fields, in every form. */
class RunnerTest {
  @Test
  void runsStreamsAndCloses() throws Exception {
    JsonModels.Handler model = request -> MockModelSupport.finalAnswer("done");
    Runner runner = new Runner(new RunnerOptions().modelProvider(JsonModels.json(model)).maxTurns(3));
    runner.sourceData(Map.of("k", "v"));
    RunnerRunRequest run = new RunnerRunRequest().agentName("runner-agent").systemPrompt("sys").userPrompt("go");
    AgentResult result = runner.run(run);
    assertEquals("done", result.content());
    assertFalse(result.traceId().isEmpty());
    assertEquals(result.history(), runner.currentHistory());
    assertEquals("done", runner.runAsync(run).get().content());
    int events = 0;
    var stream = runner.stream(run);
    for (var ignored : stream) events++;
    assertTrue(events > 0);
    runner.close();
    assertThrows(IllegalStateException.class, () -> runner.run(run));
  }

  @Test
  void refusesAPrimitiveItCannotServe() {
    IshException refused = assertThrows(IshException.class, () -> new RunnerOptions().primitives(Map.of("x", 1)));
    assertTrue(refused.getMessage().contains("primitive 'x' must be a Tool, SubagentDefinition, HostSubagent or Subagent, not number"), refused.getMessage());
  }
  @Test
  void callsTheLifecycleHookOfItsOptions() throws Exception {
    HostModelProvider model = JsonModels.json(request -> MockModelSupport.finalAnswer("done"));
    java.util.List<String> events = new java.util.concurrent.CopyOnWriteArrayList<>();
    Runner runner = new Runner(new RunnerOptions().modelProvider(model).lifecycle(request -> {
      events.add(request.path("event").asText());
      return null;
    }));
    assertEquals("done", runner.run(new RunnerRunRequest().userPrompt("go")).content());
    assertFalse(events.isEmpty());
    java.util.List<String> async = new java.util.concurrent.CopyOnWriteArrayList<>();
    IshClient.LifecycleHook.Async hook = request -> {
      async.add(request.path("event").asText());
      return java.util.concurrent.CompletableFuture.completedFuture(null);
    };
    Runner asyncRunner = new Runner(new RunnerOptions().modelProvider(model).lifecycle(hook));
    assertEquals("done", asyncRunner.runAsync(new RunnerRunRequest().userPrompt("go")).get().content());
    assertFalse(async.isEmpty());
  }

  @Test
  void anAgentRequestCopyKeepsTheHostCallbacks() throws Exception {
    java.util.List<String> events = new java.util.concurrent.CopyOnWriteArrayList<>();
    IshClient.AgentRequest original = new IshClient.AgentRequest("go")
        .modelProvider(JsonModels.json(request -> MockModelSupport.finalAnswer("copied")))
        .lifecycle(request -> {
          events.add(request.path("event").asText());
          return null;
        });
    IshClient.AgentRequest copy = new IshClient.AgentRequest(original);
    try (IshClient client = new IshClient()) {
      assertEquals("copied", AgentResult.of(client.run(copy)).content());
    }
    assertFalse(events.isEmpty());
  }
}
