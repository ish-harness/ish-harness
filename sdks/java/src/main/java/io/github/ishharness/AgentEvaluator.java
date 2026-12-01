package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Objects;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;
import java.util.function.Function;

/** Runs evaluation cases in Java while delegating scoring and artifact semantics to Rust. */
public final class AgentEvaluator {
  /** Callback that runs one case and can receive a cancellation token. */
  @FunctionalInterface
  public interface CancellableAgent {
    /**
     * Runs one evaluation input and may propagate cancellation to the underlying agent.
     *
      * @param prompt the evaluation prompt
      * @param cancellationToken the token passed to cancellable agent calls
      * @return the agent output as JSON
     */
    JsonNode run(String prompt, IshClient.CancellationToken cancellationToken);
  }

  private final EvaluationClient evaluation;
  private final Function<String, JsonNode> runAgent;
  private final CancellableAgent cancellableAgent;

    /**
   * Creates an evaluator backed by an agent callback that does not accept cancellation.
   *
   * @param evaluation the evaluation client
   * @param runAgent the callback that runs the agent
   */
  public AgentEvaluator(EvaluationClient evaluation, Function<String, JsonNode> runAgent) {
    this.evaluation = Objects.requireNonNull(evaluation, "evaluation");
    this.runAgent = Objects.requireNonNull(runAgent, "runAgent");
    this.cancellableAgent = null;
  }

    /**
   * Create an evaluator whose callback can pass cancellation to a native agent run.
   *
   * @param evaluation the evaluation client
   * @param runAgent the callback that runs the agent
   */
  public AgentEvaluator(EvaluationClient evaluation, CancellableAgent runAgent) {
    this.evaluation = Objects.requireNonNull(evaluation, "evaluation");
    this.runAgent = null;
    this.cancellableAgent = Objects.requireNonNull(runAgent, "runAgent");
  }

    /**
   * Runs cases with default concurrency and without storing replay artifacts.
   *
   * @param cases the evaluation cases
   * @return the aggregate metrics and per-case results
   */
  public JsonNode runCases(List<EvaluationClient.EvalCase> cases) {
    return runCases(cases, 4, false, true, null, null, null);
  }

  /**
   * Runs cases with default concurrency and supports cooperative cancellation.
    * @param cases the evaluation cases
    * @param cancellationToken the token passed to cancellable agent calls
    * @return the aggregate metrics and per-case results
   */
  public JsonNode runCases(
      List<EvaluationClient.EvalCase> cases, IshClient.CancellationToken cancellationToken) {
    return runCases(cases, 4, false, true, null, null, cancellationToken);
  }

  /**
   * Replays an evaluation artifact's captured source cases and saves a new artifact.
    * @param artifact evaluation artifact containing the captured source cases
    * @param concurrency maximum number of cases to execute concurrently
    * @param persistenceHandle optional persistence handle for the replay run
    * @param runId unique identifier for the persisted replay
    * @return aggregate replay metrics and per-case results
   */
  public JsonNode reexecuteArtifact(
      JsonNode artifact, int concurrency, String persistenceHandle, String runId) {
    return reexecuteArtifact(artifact, concurrency, persistenceHandle, runId, null);
  }

  /**
   * Replays an artifact while allowing the agent callback to observe cancellation.
    * @param artifact evaluation artifact containing captured source cases
    * @param concurrency maximum number of cases to execute concurrently
    * @param persistenceHandle optional persistence handle for the replay run
    * @param runId unique identifier for the persisted replay
    * @param cancellationToken the token passed to cancellable agent calls
    * @return aggregate replay metrics and per-case results
   */
  public JsonNode reexecuteArtifact(
      JsonNode artifact,
      int concurrency,
      String persistenceHandle,
      String runId,
      IshClient.CancellationToken cancellationToken) {
    JsonNode replay = evaluation.replayArtifactForExecution(artifact);
    if (!replay.path("replayable").asBoolean())
      throw new IllegalArgumentException("re-execution requires an artifact created with input capture");
    List<EvaluationClient.EvalCase> cases = new ArrayList<>();
    replay.path("cases").forEach(item -> cases.add(EvaluationClient.EvalCase.fromJson(item)));
    return runCases(cases, concurrency, true, true, persistenceHandle, runId, cancellationToken);
  }

  /**
   * Loads JSONL cases from a file and executes them with the requested concurrency.
    * @param path the document path
    * @param concurrency maximum number of cases to execute concurrently
    * @return aggregate metrics and per-case results
   */
  public JsonNode runJsonl(Path path, int concurrency) {
    return runJsonl(path, concurrency, null);
  }

  /**
   * Loads and executes JSONL cases with cooperative cancellation.
    * @param path the document path
    * @param concurrency maximum number of cases to execute concurrently
    * @param cancellationToken the token passed to cancellable agent calls
    * @return aggregate metrics and per-case results
   */
  public JsonNode runJsonl(
      Path path, int concurrency, IshClient.CancellationToken cancellationToken) {
    Objects.requireNonNull(path, "path");
    List<EvaluationClient.EvalCase> cases;
    try {
      cases = evaluation.parseJsonl(Files.readString(path));
    } catch (java.io.IOException error) {
      throw new IllegalArgumentException("Could not read evaluation JSONL: " + path, error);
    }
    return runCases(cases, concurrency, false, true, null, null, cancellationToken);
  }

  /**
   * Formats per-case results and aggregate metrics as a Markdown scoreboard.
    * @param suite aggregate evaluation result to format
    * @return the formatted Markdown scoreboard
   */
  public String formatScoreboard(JsonNode suite) {
    return evaluation.formatScoreboard(suite);
  }

  /**
   * Runs cases with artifact capture and optional persistence using default cancellation.
    * @param cases the evaluation cases
    * @param concurrency maximum number of cases to execute concurrently
    * @param captureArtifact whether to include a replay artifact
    * @param captureInputs whether the artifact should retain source inputs
    * @param persistenceHandle optional handle used to persist this run
    * @param runId unique identifier for the persisted run
    * @return the aggregate metrics and per-case results
   */
  public JsonNode runCases(
      List<EvaluationClient.EvalCase> cases,
      int concurrency,
      boolean captureArtifact,
      boolean captureInputs,
      String persistenceHandle,
      String runId) {
    return runCases(
        cases, concurrency, captureArtifact, captureInputs, persistenceHandle, runId, null);
  }

  /**
   * Executes and aggregates cases, optionally capturing and persisting a replay artifact.
    * @param cases the evaluation cases
    * @param concurrency maximum number of cases to execute concurrently
    * @param captureArtifact whether to include a replay artifact
    * @param captureInputs whether the artifact should retain source inputs
    * @param persistenceHandle optional handle used to persist this run
    * @param runId unique identifier for the persisted run
    * @param cancellationToken the token passed to cancellable agent calls
    * @return the aggregate metrics and per-case results
   */
  public JsonNode runCases(
      List<EvaluationClient.EvalCase> cases,
      int concurrency,
      boolean captureArtifact,
      boolean captureInputs,
      String persistenceHandle,
      String runId,
      IshClient.CancellationToken cancellationToken) {
    Objects.requireNonNull(cases, "cases");
    JsonNode prepared = evaluation.prepareScheduledRun(
        cases, concurrency, captureArtifact, captureInputs, persistenceHandle, runId);
    String runHandle = prepared.path("run_handle").asText();
    List<JsonNode> assignments = new ArrayList<>();
    prepared.path("assignments").forEach(item -> assignments.add(item.deepCopy()));

    ExecutorService executor =
        Executors.newFixedThreadPool(Math.max(1, assignments.size()));
    List<CompletableFuture<Void>> futures =
        assignments.stream()
            .map(
                assignment -> CompletableFuture.runAsync(
                    () -> runAssignmentLoop(assignment, runHandle, cancellationToken), executor))
            .toList();
    RuntimeException executionError = null;
    try {
      CompletableFuture.allOf(futures.toArray(CompletableFuture[]::new)).join();
    } catch (RuntimeException error) {
      Throwable cause = error;
      while (cause.getCause() != null
          && (cause instanceof java.util.concurrent.CompletionException
              || cause instanceof java.util.concurrent.ExecutionException)) {
        cause = cause.getCause();
      }
      boolean cancelled = cause instanceof java.util.concurrent.CancellationException
          || (cancellationToken != null && cancellationToken.isCancelled());
      if (cause instanceof java.util.concurrent.CancellationException cancellation) {
        executionError = cancellation;
      } else if (cancelled) {
        var cancellation = new java.util.concurrent.CancellationException("Evaluation cancelled");
        cancellation.initCause(cause);
        executionError = cancellation;
      } else {
        executionError = cause instanceof RuntimeException runtime ? runtime : error;
      }
    } finally {
      executor.shutdown();
      try {
        executor.awaitTermination(1, TimeUnit.MINUTES);
      } catch (InterruptedException error) {
        Thread.currentThread().interrupt();
      }
    }

    if (executionError != null) {
      boolean cancelled = executionError instanceof java.util.concurrent.CancellationException
          || (cancellationToken != null && cancellationToken.isCancelled());
      try {
        evaluation.finishScheduledRun(cancelled ? "cancelled" : "failed", runHandle);
      } catch (RuntimeException terminalizationError) {
        executionError.addSuppressed(terminalizationError);
      }
      throw executionError;
    }

    try {
      JsonNode finished = evaluation.finishScheduledRun("completed", runHandle);
      return finished.path("result").deepCopy();
    } catch (RuntimeException error) {
      try { evaluation.finishScheduledRun("failed", runHandle); }
      catch (RuntimeException terminalizationError) { error.addSuppressed(terminalizationError); }
      throw error;
    }
  }

  /**
   * Executes one case and returns its scored result.
    * @param item evaluation case to execute
    * @return the scored case result
   */
  public JsonNode runCase(EvaluationClient.EvalCase item) {
    return runCaseCapture(item, null).result();
  }

  /**
   * Executes one case with cooperative cancellation and returns its scored result.
    * @param item evaluation case to execute
    * @param cancellationToken the token passed to cancellable agent calls
    * @return the scored case result
   */
  public JsonNode runCase(
      EvaluationClient.EvalCase item, IshClient.CancellationToken cancellationToken) {
    return runCaseCapture(item, cancellationToken).result();
  }

  private Captured runCaseCapture(
      EvaluationClient.EvalCase item, IshClient.CancellationToken cancellationToken) {
    checkCancellation(cancellationToken);
    String timerHandle = evaluation.startRunCaseTimer();
    JsonNode agent;
    try {
      agent =
          Objects.requireNonNull(
              cancellableAgent == null
                  ? runAgent.apply(item.input())
                  : cancellableAgent.run(item.input(), cancellationToken),
              "agent result");
      checkCancellation(cancellationToken);
    } catch (RuntimeException error) {
      if (error instanceof java.util.concurrent.CancellationException) {
        evaluation.recordRunCancelled(item, timerHandle, null, null);
        throw error;
      }
      if (cancellationToken != null && cancellationToken.isCancelled()) {
        evaluation.recordRunCancelled(item, timerHandle, null, null);
        var cancelled = new java.util.concurrent.CancellationException("Evaluation cancelled");
        cancelled.initCause(error);
        throw cancelled;
      }
      String message =
          error.getMessage() == null ? error.getClass().getSimpleName() : error.getMessage();
      JsonNode recorded = evaluation.recordRunCase(item, null, message, timerHandle);
      return new Captured(recorded.path("result").deepCopy(), recorded.path("capture").deepCopy());
    }
    if (cancellationToken != null && cancellationToken.isCancelled()) {
      evaluation.recordRunCancelled(item, timerHandle, null, null);
      checkCancellation(cancellationToken);
    }
    JsonNode recorded = evaluation.recordRunCase(item, agent.deepCopy(), null, timerHandle);
    return new Captured(recorded.path("result").deepCopy(), recorded.path("capture").deepCopy());
  }

  private void runAssignmentLoop(
      JsonNode initial, String runHandle, IshClient.CancellationToken cancellationToken) {
    JsonNode assignment = initial;
    while (assignment != null && !assignment.isNull()) {
      checkCancellation(cancellationToken);
      EvaluationClient.EvalCase item = EvaluationClient.EvalCase.fromJson(assignment.path("case"));
      String assignmentId = assignment.path("assignment_id").asText();
      String timerHandle = evaluation.startRunCaseTimer();
      JsonNode agent;
      try {
        agent = Objects.requireNonNull(
            cancellableAgent == null
                ? runAgent.apply(item.input())
                : cancellableAgent.run(item.input(), cancellationToken),
            "agent result");
        checkCancellation(cancellationToken);
      } catch (RuntimeException error) {
        if (error instanceof java.util.concurrent.CancellationException
            || (cancellationToken != null && cancellationToken.isCancelled())) {
          evaluation.recordRunCancelled(item, timerHandle, runHandle, assignmentId);
          if (error instanceof java.util.concurrent.CancellationException cancellation) throw cancellation;
          throw new java.util.concurrent.CancellationException("Evaluation cancelled");
        }
        String message = error.getMessage() == null ? error.getClass().getSimpleName() : error.getMessage();
        JsonNode recorded = evaluation.recordRunCase(item, null, message, timerHandle, runHandle, assignmentId);
        JsonNode next = recorded.path("next_assignment");
        assignment = next.isObject() ? next.deepCopy() : null;
        continue;
      }
      JsonNode recorded = evaluation.recordRunCase(item, agent.deepCopy(), null, timerHandle, runHandle, assignmentId);
      JsonNode next = recorded.path("next_assignment");
      assignment = next.isObject() ? next.deepCopy() : null;
    }
  }

  private static void checkCancellation(IshClient.CancellationToken cancellationToken) {
    if (cancellationToken != null && cancellationToken.isCancelled())
      throw new java.util.concurrent.CancellationException("Evaluation cancelled");
  }

  private record Captured(JsonNode result, JsonNode capture) {}
}
