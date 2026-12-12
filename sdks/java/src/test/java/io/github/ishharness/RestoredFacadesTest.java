package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;

/** The 0.1.2 classes restored as generated facades: DurableWorkflow, RunnerCheckpointStore, ProgressiveContext, BoundedMailbox,
 * ContextOffloader, PromptCache and RemoteAgent, plus graph-run cancellation and the opt-in pending-approval error. */
class RestoredFacadesTest {

  @Test
  void durableWorkflowRunsInlineAndFallbackSteps() {
    try (var ish = IshClient.load(); var wf = new DurableWorkflow(ish.ops(), "java-dw-graph")) {
      assertTrue(wf.ownsHandle());
      assertEquals("java-dw-graph", wf.workflowId());
      wf.entry("a")
          .addStep("a", input -> Map.of("a", 1))
          .addStep("b", "named")
          .addEdge("a", "b")
          .addEdge("b", "END")
          .maxSteps(10)
          .compensateOnFailure(false);
      assertTrue(wf.validate().valid());
      assertEquals("a", wf.buildGraph().entry());
      var named = new AtomicInteger();
      var out = wf.run(Map.of("start", true), (name, input) -> {
        assertEquals("named", name);
        named.incrementAndGet();
        return Map.of("b", 2);
      });
      assertEquals(WorkflowGraphRunResponseStatus.COMPLETED, out.status());
      assertEquals(2L, out.executedSteps());
      assertEquals(1, named.get());
      assertFalse(wf.steps().isEmpty(), "steps() reads this workflow's persisted steps");
      assertNotNull(wf.executionClaims());
    }
  }

  @Test
  void durableWorkflowBuilderVariantsReachRust() {
    try (var ish = IshClient.load(); var store = new PersistenceStore(ish.ops()); var wf = new DurableWorkflow(store, "java-dw-variants")) {
      wf.entry("fan")
          .addParallelEdges("fan", "x", "y")
          .addStep("fan", input -> Map.of())
          .addStep("x", input -> Map.of("items", List.of(1, 2)))
          .addStep("y", "y-handler", node -> node.toBuilder().maxVisits(1L).build())
          .addJoinStep("join", input -> Map.of())
          .addEdge("x", "join")
          .addEdge("y", "join")
          .addMapStep("map", input -> input, "items", "mapped", 2)
          .addEdge("join", "map")
          .addConditionalEdges("map", List.of(new ConditionalBranch("END", Condition.exists("mapped"))), "END")
          .setReducer("items", StateReducer.APPEND);
      var validated = wf.validate();
      assertTrue(validated.valid());
      assertEquals(5L, validated.nodeCount());
      assertEquals(List.of("x", "y"), wf.buildGraph().parallelEdges().get("fan"));
      assertTrue(wf.buildGraph().nodes().stream().anyMatch(n -> Boolean.TRUE.equals(n.join())));
      assertEquals(List.of("x", "y"), new DurableWorkflow(store, "other").addParallelEdges("s", "x", "y").buildGraph().parallelEdges().get("s"));
      assertNotNull(new DurableWorkflow(store, "o2").addJoinStep("j", "h").addMapStep("m", "h", "items", "out", 1)
          .addConditionalEdges("j", List.of(), "END").buildGraph().conditionalEdges().get("j"));
      wf.close();
      // a borrowed handle stays open after the workflow closes
      assertFalse(wf.ownsHandle());
      assertNotNull(store.flush());
      assertNotNull(store.listWorkflows());
    }
  }

  @Test
  void graphRunCancelledDuringFirstStepNeverRunsTheSecond() {
    try (var ish = IshClient.load(); var store = new PersistenceStore(ish.ops())) {
      // DurableWorkflow.run with a token
      var token = new WorkflowStepCancellationToken();
      var second = new AtomicBoolean();
      var wf = new DurableWorkflow(store, "java-dw-cancel")
          .entry("a")
          .addStep("a", input -> {
            token.cancel();
            return Map.of("a", 1);
          })
          .addStep("b", input -> {
            second.set(true);
            return Map.of();
          })
          .addEdge("a", "b")
          .addEdge("b", "END");
      var error = assertThrows(IshException.class, () -> wf.run(Map.of(), null, token));
      assertTrue(error.getMessage().contains("workflow graph cancelled"), error.getMessage());
      assertFalse(second.get(), "step b never runs");

      // the Ops handlers path with a Cancellation
      var signal = new Cancellation();
      var secondOps = new AtomicBoolean();
      var graph = new WorkflowGraphBuilder().entry("a").addStep("a", "a").addStep("b", "b").addEdge("a", "b").addEdge("b", "END").build();
      var request = WorkflowGraphRunRequest.builder().handle(store.handle()).workflowId("java-ops-cancel").graph(graph).initialState(Map.of()).build();
      var opsError = assertThrows(IshException.class, () -> ish.ops().workflowGraphRunHandlers(request, Map.of(
          "a", (name, input) -> {
            signal.cancel();
            return Map.of();
          },
          "b", (name, input) -> {
            secondOps.set(true);
            return Map.of();
          }), null, signal));
      assertTrue(opsError.getMessage().contains("workflow graph cancelled"), opsError.getMessage());
      assertFalse(secondOps.get());
    }
  }

  @Test
  void pendingApprovalReturnsByDefaultAndThrowsWhenAsked() {
    try (var ish = IshClient.load(); var store = new PersistenceStore(ish.ops())) {
      var ran = new AtomicBoolean();
      java.util.function.Function<String, DurableWorkflow> build = id -> new DurableWorkflow(store, id)
          .entry("gate")
          .addStep("gate", input -> {
            ran.set(true);
            return Map.of();
          }, node -> node.toBuilder().requiresApproval(true).build())
          .addEdge("gate", "END");
      var paused = build.apply("java-dw-approval").run(Map.of());
      assertNull(build.apply("x").raiseOnPendingApproval(), "no SDK default: Rust's default applies");
      assertEquals(WorkflowGraphRunResponseStatus.PENDING_APPROVAL, paused.status());
      assertNotNull(paused.approval());
      assertFalse(ran.get());

      var raising = build.apply("java-dw-approval-raise").raiseOnPendingApproval(true);
      assertTrue(raising.raiseOnPendingApproval());
      var error = assertThrows(ApprovalRequiredException.class, () -> raising.run(Map.of()));
      var again = new DurableWorkflow(store, "java-dw-approval-raise2").entry("gate")
          .addStep("gate", "gate", node -> node.toBuilder().requiresApproval(true).build()).addEdge("gate", "END").run(Map.of(), (n, i) -> Map.of());
      // Rust fails the run with approval_required: its text, and details {kind, reason, snapshot_id, action, step_name, state}.
      assertEquals("approval_required", error.code());
      assertEquals("Approval required: " + error.reason(), error.getMessage());
      assertEquals(again.approval().reason(), error.reason(), "reason verbatim from Rust");
      assertEquals("gate", error.stepName());
      assertNotNull(error.state());
      assertTrue(error.reason().contains("gate"), error.reason());
      assertNotNull(error.snapshotId());
      assertEquals("gate", error.action().path("name").asText());
      raising.approve(WorkflowApproveRequest.builder().snapshotId(error.snapshotId()).build());
      raising.reject(WorkflowRejectRequest.builder().snapshotId(again.snapshotId()).feedback("no").build());
    }
  }

  @Test
  void durableWorkflowOperationMethodsFillHandleAndWorkflowId() throws Exception {
    Path dir = Files.createTempDirectory("ish-dw");
    try (var ish = IshClient.load();
        var wf = new DurableWorkflow(ish.ops(), "java-dw-ops", PersistenceCreateRequest.builder().path(dir.resolve("wf.db").toString()).build())) {
      var step = wf.runStep(WorkflowRunStepRequest.builder().operation("otel.hex").input(Map.of("value", "abc"))
          .basePayload(Map.of("length", 8)).stepName("hex").build());
      assertEquals("completed", step.status());
      assertEquals("java-dw-ops", wf.steps().get(0).workflowId());
      String key = wf.stepKey(WorkflowStepKeyRequest.builder().stepName("s").position(0L).input(Map.of()).build());
      assertFalse(key.isEmpty());
      assertNotNull(wf.decideStep(WorkflowStepDecisionRequest.builder().input(Map.of()).build()).decision());
      assertEquals(3L, wf.retryPolicy(WorkflowRetryPolicyRequest.builder().retries(2L).build()).maxAttempts());
      assertThrows(IshException.class, () -> wf.reconcileClaim(WorkflowReconcileClaimRequest.builder().stepName("none").stepKey("k")
          .resolution(WorkflowReconcileClaimRequestResolution.COMPLETED).processStopped(true).build()));

      var sync = wf.runHostStep(WorkflowCallbackStepRunRequest.builder().stepName("host").stepKey("host-key").input(Map.of("v", 1)).build(),
          input -> Map.of("echo", input.path("v").asInt()));
      assertEquals("completed", sync.status());
      var async = wf.runHostStepAsync(WorkflowCallbackStepRunRequest.builder().stepName("host2").stepKey("host2-key").input(Map.of()).build(),
          (input, cancellation) -> CompletableFuture.completedFuture((JsonNode) IshJson.MAPPER.valueToTree(Map.of("ok", true)))).toCompletableFuture().join();
      assertEquals("completed", async.status());
      var cancelled = new WorkflowStepCancellationToken();
      cancelled.cancel();
      var called = new AtomicBoolean();
      assertThrows(IshException.class, () -> wf.runHostStep(WorkflowCallbackStepRunRequest.builder().stepName("host3").stepKey("host3-key").build(),
          input -> {
            called.set(true);
            return Map.of();
          }, cancelled));
    }
  }

  @Test
  void durableWorkflowFromHandleOwnsAndClosesIt() {
    try (var ish = IshClient.load()) {
      String handle = ish.ops().persistenceCreate(PersistenceCreateRequest.builder().build()).handle();
      var wf = DurableWorkflow.fromHandle(ish.ops(), handle, "java-dw-wrap");
      assertTrue(wf.ownsHandle());
      wf.close();
      wf.close();
      assertThrows(IshException.class, () -> ish.ops().persistenceFlush(PersistenceFlushRequest.builder().handle(handle).build()));
    }
  }

  @Test
  void runnerCheckpointStoreWrapsRunnerCheckpointOperations() {
    try (var ish = IshClient.load(); var checkpoints = new RunnerCheckpointStore(ish.ops())) {
      assertNull(checkpoints.get(RunnerCheckpointGetRequest.builder().runId("missing").build()));
      checkpoints.flush();
      assertThrows(IshException.class, () -> checkpoints.reconcile(RunnerCheckpointReconcileRequest.builder().runId("missing")
          .expectedRevision(0L).sequence(1L).state(Map.of()).build()));
      try (var store = new PersistenceStore(ish.ops()); var borrowed = new RunnerCheckpointStore(store)) {
        assertEquals(store.handle(), borrowed.handle());
      }
    }
  }

  @Test
  void progressiveContextReturnsOnlyTheBlackboardTool() {
    try (var ish = IshClient.load(); var context = new ContextStore(ish.ops())) {
      var progressive = new ProgressiveContext(context, "notes");
      assertEquals("notes", progressive.defaultKey());
      var tools = progressive.getTools(ContextAgentToolsRequest.builder().build());
      assertEquals(1, tools.size());
      assertEquals(tools.size(), progressive.agentTools().size());
      assertEquals(tools.size(), new ProgressiveContext(context).getTools().size());
      progressive.close();
      assertTrue(context.agentTools(ContextAgentToolsRequest.builder().build()).size() > 1, "the borrowed context stays open");
    }
  }

  @Test
  void boundedMailboxEnforcesRustQuotas() {
    try (var ish = IshClient.load();
        var mailbox = new BoundedMailbox(ish.ops(), EventsMailboxCreateRequest.builder().maxQueueMessages(1L).overflowPolicy(EventsMailboxCreateRequestOverflowPolicy.REJECT).build())) {
      assertEquals(1L, mailbox.send(EventsMailboxSendRequest.builder().topic("t").payload(Map.of("n", 1)).build()));
      assertThrows(IshException.class, () -> mailbox.send(EventsMailboxSendRequest.builder().topic("t").payload(Map.of("n", 2)).build()));
      assertEquals(1L, mailbox.stats().len());
      assertNotNull(mailbox.pop());
      assertNull(mailbox.pop());
      assertTrue(mailbox.drainDeliveryGaps().isEmpty());
      assertEquals("workflow", mailbox.staticTelemetryTags(EventsMailboxTelemetryTagsRequest.builder()
          .messageClass("WorkflowStateTransitions").status("success").build()).eventClass());
    }
  }

  @Test
  void contextOffloaderPromptCacheAndRemoteAgent() throws Exception {
    try (var ish = IshClient.load()) {
      var offloader = new ContextOffloader(ish.ops());
      assertNull(offloader.offload(ContextOffloadOutputRequest.builder().output("small").build()));
      Path dir = Files.createTempDirectory("ish-offload");
      String path = offloader.offload(ContextOffloadOutputRequest.builder().output("x".repeat(4096)).maxBytes(16L).directory(dir.toString()).build());
      assertNotNull(path);

      var cache = new PromptCache(ish.ops());
      assertEquals("hello", cache.markCacheableText(ModelCacheableTextRequest.builder().content("hello").build()).text());
      assertEquals("ephemeral", cache.markPromptCacheable(ModelCacheableTextRequest.builder().content("hi").build()).cacheControl().type());

      var agent = new RemoteAgent(ish.ops(), "http://127.0.0.1:9/never", "key", 0.5);
      assertEquals("http://127.0.0.1:9/never", agent.url());
      assertEquals("key", agent.apiKey());
      assertEquals(0.5, agent.timeout());
      assertNull(new RemoteAgent(ish.ops(), "http://127.0.0.1:9/").apiKey());
      assertThrows(IshException.class, () -> agent.run(RemoteAgentRunRequest.builder().prompt("hi").build()));
    }
  }
}
