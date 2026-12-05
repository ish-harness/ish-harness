package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.CancellationException;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.FutureTask;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CompletionStage;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;

/** Rust-owned delegation actions and job state with host callback scheduling. */
public final class AsyncDelegationFleet implements AutoCloseable {
  @FunctionalInterface
  public interface SubagentHandler {
    CompletionStage<String> run(String prompt) throws Exception;
  }

  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final AsyncJobStore jobs;
  private final Map<String, SubagentHandler> callbacks = new ConcurrentHashMap<>();
  private final Map<String, FutureTask<Void>> tasks = new ConcurrentHashMap<>();
  private final ExecutorService executor = Executors.newCachedThreadPool();
  private final AtomicBoolean closed = new AtomicBoolean();

  public AsyncDelegationFleet(IshClient client) {
    this(client, null);
  }

  public AsyncDelegationFleet(IshClient client, String databasePath) {
    this.client = Objects.requireNonNull(client, "client");
    this.jobs = new AsyncJobStore(client, databasePath);
  }

  /** Register a host callback after Rust validates the shared subagent name. */
  public void registerSubagent(String name, SubagentHandler callback) {
    client.invoke(
        "async_job.format", JSON.valueToTree(Map.of("action", "validate_name", "subagent_name", name)));
    ensureOpen();
    callbacks.put(name, Objects.requireNonNull(callback, "callback"));
  }

  /** Add Rust-generated fleet descriptors to an agent request. */
  public IshClient.AgentRequest addTools(IshClient.AgentRequest request) {
    ensureOpen();
    Objects.requireNonNull(request, "request");
    JsonNode descriptors = client.invoke("async_job.tool_definitions", JSON.createObjectNode()).path("tools");
    for (JsonNode descriptor : descriptors) {
      String name = descriptor.path("name").asText();
      String description = descriptor.path("description").asText();
      JsonNode parameters = descriptor.get("parameters");
      request.asyncTool(
          name,
          description,
          parameters,
          arguments -> CompletableFuture.completedFuture(executeTool(name, arguments)));
    }
    return request;
  }

  private synchronized String executeTool(String name, JsonNode arguments) {
    ensureOpen();
    List<String> names = new ArrayList<>(callbacks.keySet());
    JsonNode result = jobs.toolAction(name, arguments, names);
    String action = result.path("action").asText();
    if ("launch".equals(action)) {
      start(result.path("job"));
    } else if ("cancel".equals(action) && result.path("cancel_callback").asBoolean()) {
      cancel(result.path("job").path("job_id").asText());
    }
    return result.path("text").asText();
  }

  private void start(JsonNode job) {
    String jobId = job.path("job_id").asText();
    String name = job.path("subagent_name").asText();
    String prompt = job.path("prompt").asText();
    FutureTask<Void> task = new FutureTask<>(() -> {
      String result = "";
      String error = null;
      boolean cancelled = false;
      try {
        SubagentHandler callback = callbacks.get(name);
        if (callback == null) throw new IllegalStateException("Host subagent callback is not registered.");
        var stage = Objects.requireNonNull(callback.run(prompt), "callback returned null CompletionStage");
        var future = stage.toCompletableFuture();
        try {
          result = future.get();
        } catch (InterruptedException exception) {
          future.cancel(true);
          throw exception;
        }
      } catch (InterruptedException exception) {
        Thread.currentThread().interrupt();
        cancelled = true;
      } catch (CancellationException exception) {
        cancelled = true;
      } catch (ExecutionException exception) {
        Throwable cause = exception.getCause() == null ? exception : exception.getCause();
        error = cause.getMessage();
      } catch (Throwable exception) {
        error = exception.getMessage();
      }
      try {
        jobs.recordCallbackResult(jobId, result, error, cancelled);
      } finally {
        tasks.remove(jobId);
      }
      return null;
    });
    tasks.put(jobId, task);
    executor.execute(task);
  }

  private void cancel(String jobId) {
    FutureTask<Void> task = tasks.get(jobId);
    if (task != null) task.cancel(true);
  }

  private void ensureOpen() {
    if (closed.get()) throw new IllegalStateException("AsyncDelegationFleet is closed");
  }

  @Override
  public synchronized void close() {
    if (!closed.compareAndSet(false, true)) return;
    tasks.forEach((jobId, task) -> {
      try { jobs.cancel(jobId); } catch (RuntimeException ignored) { }
      task.cancel(true);
    });
    executor.shutdownNow();
    try {
      executor.awaitTermination(30, TimeUnit.SECONDS);
    } catch (InterruptedException exception) {
      Thread.currentThread().interrupt();
    }
    jobs.close();
  }
}
