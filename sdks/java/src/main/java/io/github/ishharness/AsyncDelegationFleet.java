package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.concurrent.CancellationException;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionStage;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.FutureTask;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Function;

/** Schedules Java subagents while Rust owns durable job state. */
public final class AsyncDelegationFleet implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final AsyncJobStore jobs;

  /** Callback that runs one delegated prompt and receives its cancellation token. */
  @FunctionalInterface
  public interface CancellableSubagentExecutor {
    /** Runs a delegated prompt and may stop cooperatively when cancellation is requested. */
    CompletionStage<String> execute(String prompt, SubagentCancellationToken cancellation);
  }

  private static final class Execution {
    final SubagentCancellationToken cancellation = new SubagentCancellationToken();
    volatile CompletableFuture<?> callbackFuture;
    volatile FutureTask<Void> task;
  }

  private final Map<String, CancellableSubagentExecutor> subagents = new ConcurrentHashMap<>();
  private final Map<String, Execution> tasks = new ConcurrentHashMap<>();
  private final ExecutorService workers = Executors.newCachedThreadPool();
  private final Object lifecycleLock = new Object();
  private volatile boolean closed;
  private final AtomicReference<RuntimeException> transitionFailure = new AtomicReference<>();

  /**
   * Creates a fleet backed by the shared job store at an optional database path.
   *
   * @param client shared runtime client
   * @param databasePath optional path for the durable async-job database
   */
  public AsyncDelegationFleet(IshClient client, String databasePath) {
    this.client = Objects.requireNonNull(client, "client");
    jobs = new AsyncJobStore(client, databasePath);
  }

  /**
   * Creates a fleet using the job store's default database configuration.
   *
   * @param client shared runtime client
   */
  public AsyncDelegationFleet(IshClient client) {
    this(client, null);
  }

  /**
   * Registers an asynchronous callback that does not consume a cancellation token.
   *
   * @param name stable subagent name
   * @param execute subagent callback
   */
  public void registerSubagent(String name, Function<String, CompletionStage<String>> execute) {
    Objects.requireNonNull(execute, "execute");
    registerSubagent(name, (prompt, cancellation) -> execute.apply(prompt));
  }

  /**
   * Registers a named callback for delegated work.
   * @param name stable name used to launch this subagent
   * @param execute callback receiving the prompt and cooperative cancellation token
   */
  public void registerSubagent(String name, CancellableSubagentExecutor execute) {
    synchronized (lifecycleLock) {
      ensureOpen();
      client.invoke(
          "async_job.format",
          JSON.valueToTree(Map.of("action", "validate_name", "subagent_name", name)));
      subagents.put(name, Objects.requireNonNull(execute, "execute"));
    }
  }

  /**
   * Starts a registered subagent and returns its durable job identifier in a status message.
   *
   * @param subagentName registered subagent name
   * @param prompt prompt to delegate
   * @return a user-readable launch status and job identifier
   */
  public String launch(String subagentName, String prompt) {
    synchronized (lifecycleLock) {
      ensureOpen();
      CancellableSubagentExecutor execute = subagents.get(subagentName);
      if (execute == null)
        return format("unknown_subagent", Map.of("subagent_name", subagentName, "available", subagents.keySet()));
      JsonNode job = jobs.launch(subagentName, prompt);
      String jobId = job.path("job_id").asText();
      String effectivePrompt = job.path("prompt").asText();
      Execution execution = new Execution();
      FutureTask<Void> task =
          new FutureTask<>(
              () -> {
                String result = "";
                String callbackError = null;
                boolean wasCancelled = false;
                try {
                  execution.cancellation.throwIfCancelled();
                  CompletableFuture<String> callback =
                      execute
                          .execute(effectivePrompt, execution.cancellation)
                          .toCompletableFuture();
                  execution.callbackFuture = callback;
                  if (execution.cancellation.isCancelled()) callback.cancel(true);
                  result = callback.get();
                } catch (InterruptedException cancelled) {
                  Thread.currentThread().interrupt();
                  execution.cancellation.cancel();
                  wasCancelled = true;
                } catch (CancellationException cancelledError) {
                  execution.cancellation.cancel();
                  wasCancelled = true;
                } catch (Exception error) {
                  callbackError = callbackErrorMessage(error);
                }
                try {
                  jobs.recordCallbackResult(jobId, result, callbackError, wasCancelled);
                } catch (RuntimeException transitionError) {
                  transitionFailure.compareAndSet(null, transitionError);
                } finally {
                  tasks.remove(jobId, execution);
                }
                return null;
              });
      execution.task = task;
      tasks.put(jobId, execution);
      workers.execute(task);
      return format("launch", Map.of("subagent_name", subagentName, "job_id", jobId));
    }
  }

  /**
   * Returns the stored job record, or {@code null} when the identifier is unknown.
   *
   * @param jobId durable job identifier
   * @return the stored job record, or null when unknown
   */
  public JsonNode get(String jobId) {
    synchronized (lifecycleLock) {
      ensureOpen();
      return jobs.get(jobId);
    }
  }

  public List<JsonNode> list() {
    synchronized (lifecycleLock) {
      ensureOpen();
      return jobs.list();
    }
  }

  public JsonNode update(String jobId, String message) {
    synchronized (lifecycleLock) {
      ensureOpen();
      return jobs.update(jobId, message);
    }
  }

  public JsonNode reconcile(String jobId, String outcome, String detail) {
    synchronized (lifecycleLock) {
      ensureOpen();
      return jobs.reconcile(jobId, outcome, detail);
    }
  }

  /** Requests cancellation and returns a user-readable status message. */
  public String cancel(String jobId) {
    synchronized (lifecycleLock) {
      ensureOpen();
      Execution execution = tasks.get(jobId);
      JsonNode transition = jobs.recordCallbackResult(jobId, "", null, true);
      JsonNode job = transition.path("job");
      if (job.isMissingNode() || job.isNull())
        return format("describe", Map.of("job_id", jobId, "job", JSON.getNodeFactory().nullNode()));
      String status = transition.path("status").asText();
      if (!transition.path("updated").asBoolean() || execution == null)
        return format("already_finished", Map.of("job_id", jobId, "status", status));
      cancelExecution(execution);
      return format("cancelled", Map.of("job_id", jobId));
    }
  }

  /**
   * Registers launch, query, update, cancel, list, and reconcile tools on an agent request.
   * @param request request to augment with subagent tools
   * @return the supplied request
   */
  public IshClient.AgentRequest addTools(IshClient.AgentRequest request) {
    ensureOpen();
    Map<String, JsonNode> definitions = new HashMap<>();
    for (JsonNode tool : client.invoke("async_job.tool_definitions", JSON.createObjectNode()).path("tools"))
      definitions.put(tool.path("name").asText(), tool.deepCopy());
    request.asyncTool(
        "launch_subagent",
        toolDescription(definitions, "launch_subagent"),
        toolParameters(definitions, "launch_subagent"),
        args ->
            java.util.concurrent.CompletableFuture.completedFuture(
                launch(args.path("subagent_name").asText(), args.path("prompt").asText())));
    request.asyncTool(
        "check_subagent",
        toolDescription(definitions, "check_subagent"),
        toolParameters(definitions, "check_subagent"),
        args ->
            java.util.concurrent.CompletableFuture.completedFuture(
                describe(args.path("job_id").asText())));
    request.asyncTool(
        "update_subagent",
        toolDescription(definitions, "update_subagent"),
        toolParameters(definitions, "update_subagent"),
        args ->
            java.util.concurrent.CompletableFuture.completedFuture(
                update(args.path("job_id").asText(), args.path("message").asText()).toString()));
    request.asyncTool(
        "cancel_subagent",
        toolDescription(definitions, "cancel_subagent"),
        toolParameters(definitions, "cancel_subagent"),
        args ->
            java.util.concurrent.CompletableFuture.completedFuture(
                cancel(args.path("job_id").asText())));
    request.asyncTool(
        "list_subagents",
        toolDescription(definitions, "list_subagents"),
        toolParameters(definitions, "list_subagents"),
        args -> java.util.concurrent.CompletableFuture.completedFuture(describeAll()));
    request.asyncTool(
        "reconcile_subagent",
        toolDescription(definitions, "reconcile_subagent"),
        toolParameters(definitions, "reconcile_subagent"),
        args ->
            java.util.concurrent.CompletableFuture.completedFuture(
                reconcile(
                        args.path("job_id").asText(),
                        args.path("outcome").asText(),
                        args.path("detail").asText())
                    .toString()));
    return request;
  }

  private String describe(String jobId) {
    JsonNode job = jobs.get(jobId);
    return format("describe", Map.of("job_id", jobId, "job", job == null ? JSON.getNodeFactory().nullNode() : job));
  }

  private String describeAll() {
    return format("describe_all", Map.of("jobs", jobs.list()));
  }

  private String format(String action, Map<String, ?> fields) {
    return client.invoke("async_job.format", formatRequest(action, fields)).path("text").asText();
  }

  static com.fasterxml.jackson.databind.node.ObjectNode formatRequest(
      String action, Map<String, ?> fields) {
    var payload = JSON.createObjectNode().put("action", action);
    fields.forEach((key, value) -> payload.set(key, JSON.valueToTree(value)));
    return payload;
  }

  private static String toolDescription(Map<String, JsonNode> definitions, String name) {
    return requiredTool(definitions, name).path("description").asText();
  }

  private static JsonNode toolParameters(Map<String, JsonNode> definitions, String name) {
    return requiredTool(definitions, name).path("parameters");
  }

  private static JsonNode requiredTool(Map<String, JsonNode> definitions, String name) {
    JsonNode tool = definitions.get(name);
    if (tool == null) throw new IllegalStateException("Rust returned no async delegation tool " + name);
    return tool;
  }

  private static String callbackErrorMessage(Exception error) {
    Throwable reported = error;
    while ((reported instanceof ExecutionException
            || reported instanceof java.util.concurrent.CompletionException)
        && reported.getCause() != null) {
      reported = reported.getCause();
    }
    return reported.getMessage() == null
        ? reported.getClass().getSimpleName()
        : reported.getMessage();
  }

  @Override
  public void close() {
    List<Map.Entry<String, Execution>> stopping;
    synchronized (lifecycleLock) {
      if (closed) return;
      closed = true;
      stopping = List.copyOf(tasks.entrySet());
      workers.shutdownNow();
    }
    for (var entry : stopping) {
      try {
        JsonNode transition = jobs.recordCallbackResult(entry.getKey(), "", null, true);
        if (transition.path("updated").asBoolean()) cancelExecution(entry.getValue());
      } catch (RuntimeException error) {
        transitionFailure.compareAndSet(null, error);
        cancelExecution(entry.getValue());
      }
    }
    boolean interrupted = false;
    while (!workers.isTerminated()) {
      try {
        workers.awaitTermination(Long.MAX_VALUE, TimeUnit.NANOSECONDS);
      } catch (InterruptedException e) {
        interrupted = true;
        workers.shutdownNow();
      }
    }
    synchronized (lifecycleLock) {
      jobs.close();
    }
    if (interrupted) Thread.currentThread().interrupt();
    RuntimeException failure = transitionFailure.get();
    if (failure != null) throw new IllegalStateException("Failed to persist an async subagent callback transition.", failure);
  }

  private static void cancelExecution(Execution execution) {
    execution.cancellation.cancel();
    CompletableFuture<?> callback = execution.callbackFuture;
    if (callback != null) callback.cancel(true);
    FutureTask<Void> task = execution.task;
    if (task != null) task.cancel(true);
  }

  private void ensureOpen() {
    if (closed) throw new IllegalStateException("AsyncDelegationFleet is closed");
  }
}
