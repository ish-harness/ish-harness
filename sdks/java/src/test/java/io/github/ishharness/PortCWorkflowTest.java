package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;

/** Ported from IshClientTest: durable workflow host steps (replay, approval, retry, claims, cancellation) decided by Rust. */
class PortCWorkflowTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static WorkflowCallbackStepRunRequest.Builder step(String handle, String workflowId, String name, Object input) {
    return WorkflowCallbackStepRunRequest.builder().handle(handle).workflowId(workflowId).stepName(name).input(input);
  }

  private static WorkflowCallbackStepRunResponse run(IshClient ish, WorkflowCallbackStepRunRequest request, IshClient.HostStepExecutor executor) {
    return ish.runWorkflowStepAsync(request, executor, new WorkflowStepCancellationToken()).toCompletableFuture().join();
  }

  private static IshClient.HostStepExecutor sync(java.util.function.Function<JsonNode, JsonNode> function) {
    return (input, cancellation) -> CompletableFuture.completedFuture(function.apply(input));
  }

  private static PersistenceWorkflowStepsResponse steps(IshClient ish, String handle, String workflowId) {
    return ish.ops().persistenceWorkflowSteps(PersistenceWorkflowStepsRequest.builder().handle(handle).workflowId(workflowId).build());
  }

  @Test
  void hostStepExceptionIsTheCauseOfTheRustFailure() {
    try (var ish = IshClient.load(); var store = new PersistenceStore(ish.ops())) {
      var thrown = new IllegalArgumentException("host step exploded");
      var request = step(store.handle(), "java-host-step-cause", "explode", Map.of("value", 1)).stepKey("explode-key").retries(0L).build();
      var direct = assertThrows(IshException.class, () -> ish.ops().workflowCallbackStepRunHandler(request, input -> {
        throw thrown;
      }));
      assertSame(thrown, direct.getCause(), "typed handler");
      var asyncRequest = request.toBuilder().workflowId("java-host-step-cause-async").build();
      var failure = assertThrows(CompletionException.class, () -> run(ish, asyncRequest, (input, cancellation) -> CompletableFuture.failedFuture(thrown)));
      assertInstanceOf(IshException.class, failure.getCause());
      assertSame(thrown, failure.getCause().getCause(), "runWorkflowStepAsync");
      var graph = new WorkflowGraphBuilder().entry("a").addStep("a", "explode").addEdge("a", "END").build();
      var graphRequest = WorkflowGraphRunRequest.builder().handle(store.handle()).workflowId("java-graph-cause").graph(graph).initialState(Map.of()).build();
      var graphFailure = assertThrows(IshException.class, () -> ish.ops().workflowGraphRunHandlers(graphRequest, Map.of("explode", (name, input) -> {
        throw thrown;
      })));
      assertSame(thrown, graphFailure.getCause(), "graph step");
    }
  }

  @Test
  void durableHostStepWithOmittedKeyUsesRustError() {
    try (var ish = IshClient.load(); var store = new PersistenceStore(ish.ops())) {
      var invoked = new AtomicBoolean();
      var request = step(store.handle(), "java-callback-defaults", "defaults", Map.of("value", 1)).stepKey(null).build();
      var failure = assertThrows(Exception.class, () -> run(ish, request, sync(input -> {
        invoked.set(true);
        return MAPPER.getNodeFactory().numberNode(1);
      })));
      Throwable cause = failure instanceof CompletionException && failure.getCause() != null ? failure.getCause() : failure;
      assertInstanceOf(IshException.class, cause);
      assertTrue(cause.getMessage().contains("step_key is required"), cause.getMessage());
      assertFalse(invoked.get());
    }
  }

  @Test
  void durableHostStepPositionDoesNotGenerateKeyInJava() {
    try (var ish = IshClient.load(); var store = new PersistenceStore(ish.ops())) {
      var invoked = new AtomicBoolean();
      var request = step(store.handle(), "java-callback-position-only", "position-only", Map.of("value", 1)).position(0L).stepKey(null).build();
      var failure = assertThrows(Exception.class, () -> run(ish, request, sync(input -> {
        invoked.set(true);
        return MAPPER.getNodeFactory().numberNode(1);
      })));
      Throwable cause = failure instanceof CompletionException && failure.getCause() != null ? failure.getCause() : failure;
      assertInstanceOf(IshException.class, cause);
      assertTrue(cause.getMessage().contains("step_key is required"), cause.getMessage());
      assertFalse(invoked.get());
    }
  }

  @Test
  void durableWorkflowUsesRustDefaultPositionAndExplicitHostStepKey() {
    try (var ish = IshClient.load(); var store = new PersistenceStore(ish.ops())) {
      Map<String, Object> input = Map.of("text", "same input");
      var calls = new AtomicInteger();
      String workflowId = "explicit-step-identity";
      var operation = ish.ops().workflowRunStep(WorkflowRunStepRequest.builder().handle(store.handle()).workflowId(workflowId)
          .stepName("hash").operation("crypto.sha256").input(input).build());
      var replay = ish.ops().workflowRunStep(WorkflowRunStepRequest.builder().handle(store.handle()).workflowId(workflowId)
          .stepName("hash").operation("crypto.sha256").input(input).build());
      assertEquals(String.valueOf(((Map<?, ?>) operation.output()).get("sha256")), String.valueOf(((Map<?, ?>) replay.output()).get("sha256")));
      assertFalse(String.valueOf(((Map<?, ?>) operation.output()).get("sha256")).isBlank());
      String expectedKey = ish.ops().workflowStepKey(WorkflowStepKeyRequest.builder().stepName("hash").position(0L).input(input).build()).stepKey();
      assertEquals(expectedKey, steps(ish, store.handle(), workflowId).steps().get(0).stepKey());

      var request = step(store.handle(), workflowId, "host", input).stepKey("host-step-1").requiresApproval(false).retries(0L)
          .backoffSeconds(0.5).backoffFactor(2.0).build();
      java.util.function.Function<JsonNode, JsonNode> execute = value -> MAPPER.getNodeFactory().numberNode(calls.incrementAndGet());
      var first = run(ish, request, sync(execute));
      var replayed = run(ish, request, sync(execute));
      assertEquals(first.output(), replayed.output());
      assertEquals(1, first.output());
      assertEquals(1, calls.get());
    }
  }

  @Test
  void durableWorkflowRunsHostCallbackAndReplaysFromRust() {
    try (var ish = IshClient.load(); var store = new PersistenceStore(ish.ops())) {
      var executions = new AtomicInteger();
      var input = MAPPER.createObjectNode().put("value", 41);
      var request = step(store.handle(), "java-host-callback-check", "host-callback", input).stepKey("host-callback-key")
          .requiresApproval(false).retries(0L).backoffSeconds(0.0).backoffFactor(2.0).build();
      var first = run(ish, request, sync(value -> {
        executions.incrementAndGet();
        return MAPPER.createObjectNode().put("value", value.path("value").asInt() + 1);
      }));
      var replay = run(ish, request, sync(value -> {
        executions.incrementAndGet();
        return MAPPER.createObjectNode().put("value", -1);
      }));
      assertEquals(Map.of("value", 42), first.output());
      assertEquals(first.output(), replay.output());
      assertEquals(1, executions.get());
      assertEquals(2, steps(ish, store.handle(), "java-host-callback-check").steps().size());
    }
  }

  @Test
  void durableWorkflowHostCallbackSharesApprovalAndRetryWithRust() {
    try (var ish = IshClient.load(); var store = new PersistenceStore(ish.ops())) {
      var attempts = new AtomicInteger();
      String workflowId = "java-host-callback-approval-check";
      var input = MAPPER.createObjectNode().put("value", 8);
      var request = step(store.handle(), workflowId, "approved-work", input).stepKey("approved-host-callback")
          .requiresApproval(true).retries(1L).backoffSeconds(0.0).backoffFactor(1.0).build();
      var paused = run(ish, request, sync(value -> value));
      assertEquals("pending_approval", paused.status());
      assertEquals("pending_approval", steps(ish, store.handle(), workflowId).steps().get(0).status());
      ish.ops().workflowApprove(WorkflowApproveRequest.builder().handle(store.handle()).snapshotId(paused.snapshotId()).build());
      var output = run(ish, request, sync(value -> {
        if (attempts.incrementAndGet() == 1) throw new IllegalStateException("retry this callback");
        return MAPPER.createObjectNode().put("value", value.path("value").asInt() + 1);
      }));
      assertEquals(Map.of("value", 9), output.output());
      assertEquals(2, attempts.get());
      var recorded = steps(ish, store.handle(), workflowId).steps();
      assertEquals("completed", recorded.get(recorded.size() - 1).status());
    }
  }

  @Test
  void durableWorkflowTerminalHostCallbackFailureRequiresExplicitReconciliation() {
    try (var ish = IshClient.load(); var store = new PersistenceStore(ish.ops())) {
      var executions = new AtomicInteger();
      String workflowId = "java-host-callback-terminal-failure-check";
      var input = MAPPER.createObjectNode().put("value", 8);
      var request = step(store.handle(), workflowId, "terminal-work", input).stepKey("terminal-host-callback")
          .requiresApproval(false).retries(0L).backoffSeconds(0.0).backoffFactor(1.0).build();
      var failure = assertThrows(CompletionException.class, () -> run(ish, request, sync(value -> {
        executions.incrementAndGet();
        throw new IllegalStateException("terminal callback failure");
      })));
      assertTrue(failure.getCause().getMessage().contains("terminal callback failure"), String.valueOf(failure.getCause()));
      assertEquals(1, executions.get());
      var recorded = steps(ish, store.handle(), workflowId);
      assertEquals("failed", recorded.steps().get(0).status());
      assertEquals("uncertain", recorded.executionClaims().get(0).status());
      var retry = assertThrows(CompletionException.class, () -> run(ish, request, sync(value -> {
        executions.incrementAndGet();
        return MAPPER.createObjectNode().put("value", 9);
      })));
      assertTrue(retry.getCause().getMessage().contains("active or unresolved prior execution"), String.valueOf(retry.getCause()));
      assertEquals(1, executions.get());
    }
  }

  @Test
  void durableWorkflowAtomicallyClaimsHostStepAcrossPersistenceHandles() throws Exception {
    var directory = Files.createTempDirectory("ish-workflow-claim-race-");
    var database = directory.resolve("workflow.db");
    var executions = new AtomicInteger();
    var callbackStarted = new CompletableFuture<Void>();
    var releaseCallback = new CompletableFuture<JsonNode>();
    try (var ish = IshClient.load();
        var storeA = new PersistenceStore(ish.ops(), PersistenceCreateRequest.builder().path(database.toString()).build());
        var storeB = new PersistenceStore(ish.ops(), PersistenceCreateRequest.builder().path(database.toString()).build())) {
      var input = MAPPER.createObjectNode().put("amount", 5);
      WorkflowCallbackStepRunRequest.Builder template = step(storeA.handle(), "shared-claim-race", "charge", input).stepKey("race-key")
          .requiresApproval(false).retries(0L).backoffSeconds(0.0).backoffFactor(1.0);
      var first = ish.runWorkflowStepAsync(template.build(), (value, token) -> {
        executions.incrementAndGet();
        callbackStarted.complete(null);
        return releaseCallback;
      }, new WorkflowStepCancellationToken());
      callbackStarted.get(10, TimeUnit.SECONDS);
      var conflict = assertThrows(CompletionException.class, () -> run(ish, template.handle(storeB.handle()).build(), (value, token) -> {
        executions.incrementAndGet();
        return CompletableFuture.completedFuture((JsonNode) MAPPER.createObjectNode().put("charged", true));
      }));
      assertTrue(conflict.getCause().getMessage().contains("active or unresolved prior execution"), String.valueOf(conflict.getCause()));
      assertEquals(1, executions.get());
      releaseCallback.complete(MAPPER.createObjectNode().put("charged", true));
      assertEquals(Map.of("charged", true), first.toCompletableFuture().join().output());
      assertEquals(1, executions.get());
    } finally {
      for (var suffix : List.of("", "-wal", "-shm")) Files.deleteIfExists(Path.of(database + suffix));
      Files.deleteIfExists(directory);
    }
  }

  @Test
  void durableWorkflowDelegatesMissingWorkflowIdValidationToRust() {
    try (var ish = IshClient.load(); var store = new PersistenceStore(ish.ops())) {
      WorkflowGraph graph = new WorkflowGraphBuilder().entry("step").addStep("step", "noop").addEdge("step", "END").build();
      var request = WorkflowGraphRunRequest.builder().graph(graph).handle(store.handle()).initialState(Map.of()).workflowId(null).build();
      var error = assertThrows(IshException.class,
          () -> ish.ops().workflowGraphRunHandlers(request, Map.of(), (name, state) -> Map.of()));
      assertTrue(error.getMessage().contains("workflow_id is required"), error.getMessage());
    }
  }

  @Test
  void durableWorkflowCancellationStopsRetriesAndPersistsFailedClaim() throws Exception {
    var cancellation = new WorkflowStepCancellationToken();
    var attempts = new AtomicInteger();
    var callbackStarted = new CountDownLatch(1);
    try (var ish = IshClient.load(); var store = new PersistenceStore(ish.ops())) {
      String workflowId = "java-host-callback-cancel-check";
      var pending = new CompletableFuture<JsonNode>();
      var request = step(store.handle(), workflowId, "cancel-work", MAPPER.createObjectNode().put("value", 1)).stepKey("cancelled-host-callback")
          .requiresApproval(false).retries(2L).backoffSeconds(0.0).backoffFactor(1.0).build();
      var running = ish.runWorkflowStepAsync(request, (value, token) -> {
        attempts.incrementAndGet();
        callbackStarted.countDown();
        return pending;
      }, cancellation);
      assertTrue(callbackStarted.await(5, TimeUnit.SECONDS), "host callback should start before cancellation");
      cancellation.cancel();
      assertThrows(CompletionException.class, () -> running.toCompletableFuture().join());
      assertTrue(pending.isCancelled());
      assertEquals(1, attempts.get());
      var recorded = steps(ish, store.handle(), workflowId);
      assertEquals("failed", recorded.steps().get(0).status());
      assertEquals("uncertain", recorded.executionClaims().get(0).status());
    }
  }
}
