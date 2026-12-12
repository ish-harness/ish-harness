package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;

/** Every agent call in a blocking and an asynchronous form, Rust's rule for an asynchronous host callback in a blocking call
 * (async_handler_in_sync_call), and tools, workflows and subagents registered as lists or one at a time. */
class CallFormsTest {
  private static JsonNode parameters() {
    ObjectNode schema = IshJson.MAPPER.createObjectNode().put("type", "object");
    schema.putObject("properties").putObject("value").put("type", "string");
    return schema;
  }

  private static IshClient.AgentRequest echoRun(IshClient.AgentTool echo) {
    AtomicInteger calls = new AtomicInteger();
    return new IshClient.AgentRequest("go").addTool(echo).modelProvider(model -> calls.getAndIncrement() == 0
        ? MockModelSupport.toolCall("echo", Map.of("value", "x")) : MockModelSupport.finalAnswer("done"));
  }

  private static IshClient.AgentTool pendingEcho() {
    return IshClient.AgentTool.ofAsync("echo", "Echo", parameters(),
        arguments -> CompletableFuture.supplyAsync(() -> "echo:ok", CompletableFuture.delayedExecutor(50, TimeUnit.MILLISECONDS)));
  }

  @Test
  void aPendingAsyncToolFailsABlockingRunWithRustsCodeAndIsAwaitedByTheAsyncForm() throws Exception {
    try (IshClient ish = IshClient.load()) {
      AsyncHandlerInSyncCallException refused = assertThrows(AsyncHandlerInSyncCallException.class, () -> ish.run(echoRun(pendingEcho())));
      assertEquals("async_handler_in_sync_call", refused.code());
      assertEquals("done", ish.runAsync(echoRun(pendingEcho())).get().path("content").asText());
      List<JsonNode> events = new CopyOnWriteArrayList<>();
      assertThrows(AsyncHandlerInSyncCallException.class, () -> ish.stream(echoRun(pendingEcho()), events::add));
      assertEquals("done", ish.streamAsync(echoRun(pendingEcho()), events::add).get().path("content").asText());
      // A stage already complete when the callback returns is a synchronous answer.
      var completed = IshClient.AgentTool.ofAsync("echo", "Echo", parameters(), arguments -> CompletableFuture.completedFuture("echo:ok"));
      assertEquals("done", ish.run(echoRun(completed)).path("content").asText());
    }
  }

  @Test
  void aPendingAsyncPolicyFailsABlockingRunAndEveryPolicyKindHasBothForms() throws Exception {
    try (IshClient ish = IshClient.load()) {
      var echo = IshClient.AgentTool.of("echo", "Echo", parameters(), arguments -> "echo:ok");
      IshClient.PolicyEvaluator allow = request -> true;
      IshClient.PolicyEvaluator allowNow = request -> CompletableFuture.completedFuture(true);
      assertEquals("done", ish.runWithPolicy(echoRun(echo), allowNow).path("content").asText());
      assertEquals("done", ish.runWithPolicyAsync(echoRun(echo), allow).get().path("content").asText());
      List<JsonNode> events = new CopyOnWriteArrayList<>();
      assertEquals("done", ish.streamWithPolicy(echoRun(echo), events::add, allowNow).path("content").asText());
      assertEquals("done", ish.streamWithPolicyAsync(echoRun(echo), events::add, allow).get().path("content").asText());
      IshClient.PolicyEvaluator later = request -> CompletableFuture.supplyAsync(() -> true, CompletableFuture.delayedExecutor(50, TimeUnit.MILLISECONDS));
      var withLiteral = echoRun(echo).sanitizeLiteralArguments(true);
      IshException refused = assertThrows(IshException.class, () -> ish.runWithPolicy(withLiteral, later));
      assertEquals("async_handler_in_sync_call", refused.code(), String.valueOf(refused));
    }
  }

  @Test
  void agentRunTakesACancellationTokenInBothForms() throws Exception {
    try (IshClient ish = IshClient.load()) {
      var echo = IshClient.AgentTool.of("echo", "Echo", parameters(), arguments -> "echo:ok");
      try (var live = new IshClient.CancellationToken()) {
        assertEquals("done", new Agent(ish, echoRun(echo)).run("go", live).path("content").asText());
        assertEquals("done", new Agent(ish, echoRun(echo)).runAsync(live).toCompletableFuture().get().path("content").asText());
      }
      try (var cancelled = new IshClient.CancellationToken()) {
        cancelled.cancel();
        IshException stopped = assertThrows(IshException.class, () -> new Agent(ish, echoRun(echo)).run(cancelled));
        assertTrue(stopped.code().contains("cancel"), stopped.code());
      }
    }
  }

  @Test
  void toolsWorkflowsAndSubagentsRegisterAsListsOrOneAtATime() {
    var echo = IshClient.AgentTool.of("echo", "Echo", parameters(), arguments -> "echo:ok");
    var lookup = IshClient.AgentTool.ofAsync("lookup", "Look up", parameters(), arguments -> CompletableFuture.completedFuture("lookup:ok"))
        .options(new IshClient.AgentToolOptions().readOnly(true));
    var publish = IshClient.AgentTool.of("publish", "Publish", parameters(), (arguments, token) -> "publish:ok");
    var helper = new IshClient.AgentSubagent("helper", "Help.").description("Helps");
    JsonNode lists = new IshClient.AgentRequest("go").addTools(List.of(echo, lookup)).addWorkflows(List.of(publish)).addSubagents(List.of(helper)).toJson();
    JsonNode single = new IshClient.AgentRequest("go").addTool(echo).addTool(lookup).addWorkflow(publish).addSubagent(helper).toJson();
    assertEquals(lists, single);
    assertEquals(true, lists.path("tools").get(1).path("read_only").asBoolean());
    assertEquals("publish", lists.path("workflows").get(0).path("name").asText());
    assertEquals("helper", lists.path("subagents").get(0).path("name").asText());
    assertEquals(List.of("echo", "lookup", "publish"), names(lists.path("registered_tools")));
  }

  private static List<String> names(JsonNode array) {
    List<String> out = new ArrayList<>();
    array.forEach(item -> out.add(item.asText()));
    return out;
  }
}
