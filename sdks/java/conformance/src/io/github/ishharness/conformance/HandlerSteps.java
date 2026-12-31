package io.github.ishharness.conformance;

import io.github.ishharness.*;
import io.github.ishharness.errors.*;
import io.github.ishharness.types.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.List;
import java.util.Map;
import java.util.TreeMap;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;

/** The operation_sequence steps of the handler-concurrency, cancellation, async-handler, host-task and cleanup cases: each answers the
 * dict the case's `fields` pick from, the same in every SDK's runner. */
final class HandlerSteps {
  private HandlerSteps() {}

  private static ObjectNode obj() {
    return Host.F.objectNode();
  }

  /** The step's result, or null when `step` is not one of these steps. */
  static JsonNode run(JsonNode step) throws Exception {
    if (step.get("handler_overlap") != null) {
      return handlerOverlap(step.get("handler_overlap"));
    }
    if (step.get("handler_cancel_poll") != null) {
      return handlerCancelPoll(step.get("handler_cancel_poll").path("call").asText());
    }
    if (step.get("async_handler_refusal") != null) {
      return asyncHandlerRefusal();
    }
    if (step.get("host_task_cancel") != null) {
      return hostTaskCancel();
    }
    if (step.get("token_release") != null) {
      return tokenRelease(step.get("token_release").path("scenario").asText());
    }
    if (step.get("after_the_end") != null) {
      return afterTheEnd();
    }
    if (step.get("lazy_close") != null) {
      return lazyClose();
    }
    if (step.get("typed_history") != null) {
      return typedHistory();
    }
    if (step.get("failing_model_stream") != null) {
      return failingModelStream();
    }
    if (step.get("close_warnings") != null) {
      return closeWarnings();
    }
    if (step.get("storage_directory") != null) {
      return storageDirectory();
    }
    return null;
  }

  /** `after_the_end`: what an object kept past its call, or past its close, answers. */
  private static JsonNode afterTheEnd() {
    var kept = new java.util.concurrent.atomic.AtomicReference<Cancellation>();
    Cancellation outer = new Cancellation();
    try (var persistence = new io.github.ishharness.Persistence(new io.github.ishharness.PersistenceOptions().withMode(io.github.ishharness.types.WalMode.MEMORY))) {
      new io.github.ishharness.SideEffect(persistence).execute("intent", "step", "keep", io.github.ishharness.types.SideEffectCapabilityTier.STABLE_IDEMPOTENCY, (arguments, cancellation) -> {
        kept.set(cancellation);
        return true;
      }, new io.github.ishharness.types.TransactionalSideEffectRunRequest().withCancellation(outer));
    }
    boolean before = kept.get().isCancelled();
    outer.cancel();
    var sandbox = new io.github.ishharness.Sandbox(new io.github.ishharness.SandboxOptions().withRootDir(System.getenv("ISH_CONFORMANCE_STORAGE_DIR")));
    sandbox.close();
    String code = null;
    try {
      sandbox.getRootDir();
    } catch (io.github.ishharness.errors.IshError error) {
      code = error.getCode();
    }
    return obj().put("cancelled_before", before).put("cancelled_after", kept.get().isCancelled()).put("accessor_code", code);
  }

  /** `lazy_close`: a class closed right after construction is closed, a later use fails with handle_closed, and a second close succeeds. */
  private static JsonNode lazyClose() {
    Metrics metrics = new Metrics();
    boolean first = true;
    try {
      metrics.close();
    } catch (RuntimeException error) {
      first = false;
    }
    String code = null;
    try {
      metrics.snapshot();
    } catch (IshError error) {
      code = error.getCode();
    }
    boolean second = true;
    try {
      metrics.close();
    } catch (RuntimeException error) {
      second = false;
    }
    return obj().put("first_close_ok", first).put("use_code", code).put("second_close_ok", second);
  }

  /** `typed_history`: a run whose history, built from the SDK's own message type, holds a user message with its content never set. */
  private static JsonNode typedHistory() {
    AtomicBoolean asked = new AtomicBoolean();
    Agent agent = new Agent().withModelHandler((request, chunks) -> {
      asked.set(true);
      return new ModelResponse().withContent("answered");
    });
    String code = "none";
    try {
      agent.run("next", new AgentRunRequest().withHistory(List.of(new ChatMessage().withRole("user"))));
    } catch (IshError error) {
      code = error.getCode();
    }
    return obj().put("code", code).put("model_asked", asked.get());
  }

  /** `failing_model_stream`: a streamed run whose model handler fails ends the event loop normally, and result() reports the failure. */
  private static JsonNode failingModelStream() {
    ObjectNode out = obj();
    out.put("loop_ended", true).put("loop_code", "none");
    out.putNull("result_code");
    Agent agent = new Agent().withModelHandler((request, chunks) -> {
      throw new IllegalStateException("the model is down");
    });
    try (AgentStream stream = agent.stream("go")) {
      try {
        for (StreamEvent event : stream) {
          event.getEventType();
        }
      } catch (IshError error) {
        out.put("loop_ended", false).put("loop_code", error.getCode());
      }
      try {
        stream.result();
      } catch (IshError error) {
        out.put("result_code", error.getCode());
      }
    }
    return out;
  }

  /** `close_warnings`: a sandbox that left nothing running holds no close warnings, before it is closed, after it, and after a second close. */
  private static JsonNode closeWarnings() {
    Sandbox sandbox = new Sandbox(new SandboxOptions().withRootDir(System.getenv("ISH_CONFORMANCE_STORAGE_DIR")));
    boolean before = sandbox.closeWarnings() == null;
    sandbox.close();
    boolean after = sandbox.closeWarnings() == null;
    sandbox.close();
    return obj().put("before", before).put("after", after).put("closed_twice", sandbox.closeWarnings() == null);
  }

  /** `storage_directory`: a Context built over a storage directory answers it from storageDirectory() right after construction, and one built without answers none. */
  private static JsonNode storageDirectory() {
    String directory = System.getenv("ISH_CONFORMANCE_STORAGE_DIR");
    Context withStorage = new Context(new ContextOptions().withStorageDir(directory));
    Context withoutStorage = new Context(new ContextOptions());
    try {
      String found = withStorage.storageDirectory(); // Rust answers the canonical path: absolute, and the directory it made carries the name asked for
      boolean named = found != null && java.nio.file.Paths.get(found).isAbsolute()
          && java.nio.file.Paths.get(found).getFileName().equals(java.nio.file.Paths.get(directory).getFileName());
      return obj().put("directory", named).put("no_directory", withoutStorage.storageDirectory() == null);
    } finally {
      withStorage.close();
      withoutStorage.close();
    }
  }

  // ---- a workflow graph run over one handler --------------------------------------------------------------------------

  /** A graph run: a typed request over a fresh in-memory persistence. */
  private static final class Graph {
    final String handle;
    final JsonNode request;

    /** A graph of one map_fan_out node (one plain step when `items` is 0) served by `handler`. */
    Graph(String workflowId, String handler, int items) {
      ObjectNode node = obj().put("id", "node").put("kind", items == 0 ? "step" : "map_fan_out").put("handler", handler);
      if (items > 0) {
        node.put("items_path", "items").put("output_key", "mapped").put("max_concurrency", items);
      }
      ObjectNode state = obj();
      ArrayNode list = state.putArray("items");
      for (int index = 0; index < items; index++) {
        list.add(index);
      }
      ObjectNode graph = obj().put("entry", "node").put("max_steps", 5);
      graph.putArray("nodes").add(node);
      graph.putObject("edges").putArray("node").add("END");
      this.handle = store();
      this.request = typedRequest(workflowId, state, graph);
    }

    /** The step `first` followed by the step `after` (Rust checks the call's token between steps). */
    Graph(String workflowId, String first, String after, boolean twoSteps) {
      ObjectNode graph = obj().put("entry", "first").put("max_steps", 5);
      graph.putArray("nodes").add(obj().put("id", "first").put("kind", "step").put("handler", first)).add(obj().put("id", "second").put("kind", "step").put("handler", after));
      ObjectNode edges = graph.putObject("edges");
      edges.putArray("first").add("second");
      edges.putArray("second").add("END");
      this.handle = store();
      this.request = typedRequest(workflowId, obj(), graph);
    }

    private static String store() {
      return Host.callEnvelope("persistence.create", obj().put("mode", "memory")).path("data").path("handle").asText();
    }

    private static JsonNode typedRequest(String workflowId, ObjectNode state, ObjectNode graph) {
      ObjectNode body = obj().put("workflow_id", workflowId);
      body.set("initial_state", state);
      body.set("graph", graph);
      return body;
    }

    void close() {
      Host.callEnvelope("handle.close", obj().put("handle", handle));
    }
  }

  /** The code of the error a graph run raised, or null when it succeeded. */
  private static String codeOf(Throwable error) {
    Throwable cause = error instanceof CompletionException && error.getCause() != null ? error.getCause() : error;
    return cause instanceof IshError ish ? ish.getCode() : cause.getClass().getSimpleName();
  }

  private static void sleep(long millis) {
    UErrors.sleep(millis);
  }

  // ---- handler_overlap ----------------------------------------------------------------------------------------------

  private static JsonNode handlerOverlap(JsonNode spec) {
    String call = spec.path("call").asText();
    int items = spec.path("items").asInt();
    AtomicInteger running = new AtomicInteger();
    AtomicInteger peak = new AtomicInteger();
    AtomicInteger served = new AtomicInteger();
    ToolHandler probe = ToolHandler.blocking((name, arguments, cancel) -> {
      int now = running.incrementAndGet();
      peak.accumulateAndGet(now, Math::max);
      sleep(100);
      running.decrementAndGet();
      served.incrementAndGet();
      return arguments;
    });
    ObjectNode out = obj();
    if (call.equals("fleet")) {
      Long bound = spec.has("max_concurrency") ? spec.get("max_concurrency").asLong() : null;
      ObjectNode open = obj();
      if (bound != null) {
        open.put("max_concurrency", bound);
      }
      try (Over fleet = Host.openAsyncFleet(Host.toJson(Host.typed(AsyncJobsOpenFleetRequest.class, open)), Map.of("worker", probe))) {
        for (int index = 0; index < items; index++) {
          fleet.call("launch", obj().put("subagent_name", "worker").put("prompt", "p" + index));
        }
        fleet.call("drain", obj().put("timeout_seconds", 30));
        JsonNode reported = fleet.opened().get("max_concurrency");
        out.set("reported_bound", reported == null ? Host.F.nullNode() : reported);
      }
    } else {
      Graph graph = new Graph("overlap_" + call, "probe", items);
      try {
        if (call.equals("blocking")) {
          Host.runGraph(graph.handle, graph.request, Map.of("probe", probe), null, null);
        } else {
          Host.runGraphAsync(graph.handle, graph.request, Map.of("probe", probe), null, null).join();
        }
      } finally {
        graph.close();
      }
    }
    out.put("served", served.get());
    out.put("peak", peak.get());
    out.put("overlapped", peak.get() > 1);
    return out;
  }

  // ---- handler_cancel_poll ------------------------------------------------------------------------------------------

  private static JsonNode handlerCancelPoll(String call) {
    Cancellation outer = new Cancellation();
    AtomicBoolean observed = new AtomicBoolean();
    CountDownLatch finished = new CountDownLatch(1);
    ToolHandler poll = ToolHandler.blocking((name, arguments, cancel) -> {
      outer.cancel();
      // The call ends at Rust's cancel, which may be before this function returns: poll late, so the read below has to wait for it.
      sleep(200);
      long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
      while (!cancel.isCancelled() && System.nanoTime() < deadline) {
        sleep(5);
      }
      observed.set(cancel.isCancelled());
      finished.countDown();
      return arguments;
    });
    Graph graph = new Graph("cancel_poll", "poll", "after", true);
    String code = null;
    try {
      if (call.equals("blocking")) {
        Host.runGraph(graph.handle, graph.request, Map.of("poll", poll, "after", ToolHandler.blocking((name, arguments, cancel) -> Host.F.objectNode().put("ok", 1))), null, outer);
      } else {
        Host.runGraphAsync(graph.handle, graph.request, Map.of("poll", poll, "after", ToolHandler.blocking((name, arguments, cancel) -> Host.F.objectNode().put("ok", 1))), null, outer).join();
      }
    } catch (RuntimeException error) {
      code = codeOf(error);
    } finally {
      graph.close();
    }
    try {
      finished.await(10, TimeUnit.SECONDS);
    } catch (InterruptedException interrupted) {
      Thread.currentThread().interrupt();
    }
    ObjectNode out = obj();
    out.put("code", code);
    out.put("observed", observed.get());
    return out;
  }

  // ---- async_handler_refusal ----------------------------------------------------------------------------------------

  private static JsonNode asyncHandlerRefusal() {
    AtomicBoolean invoked = new AtomicBoolean();
    // Java has no blocking handler that returns an awaitable (the type of ToolHandler.blocking is a plain JSON value), so both steps register the
    // handler as asynchronous; Rust refuses it when it is told (ish_ffi_callback_answers_later).
    ToolHandler handler = ToolHandler.asynchronous((name, arguments, cancel) -> {
      invoked.set(true);
      return CompletableFuture.completedFuture(arguments);
    });
    Graph graph = new Graph("async_refusal", "later", 0);
    String code = null;
    try {
      Host.runGraph(graph.handle, graph.request, Map.of("later", handler), null, null);
    } catch (RuntimeException error) {
      code = codeOf(error);
    } finally {
      graph.close();
    }
    ObjectNode out = obj();
    out.put("code", code);
    out.put("invoked", invoked.get());
    return out;
  }

  // ---- host_task_cancel ---------------------------------------------------------------------------------------------

  private static JsonNode hostTaskCancel() throws InterruptedException {
    CountDownLatch started = new CountDownLatch(1);
    AtomicBoolean saw = new AtomicBoolean();
    ToolHandler wait = ToolHandler.blocking((name, arguments, cancel) -> {
      started.countDown();
      long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
      while (!cancel.isCancelled() && System.nanoTime() < deadline) {
        sleep(5);
      }
      saw.set(cancel.isCancelled());
      return arguments;
    });
    Graph graph = new Graph("host_task", "wait", 0);
    try {
      CompletableFuture<JsonNode> future = Host.runGraphAsync(graph.handle, graph.request, Map.of("wait", wait), null, new Cancellation());
      started.await(10, TimeUnit.SECONDS);
      boolean cancelled = future.cancel(true);
      for (int index = 0; index < 1000 && !saw.get(); index++) {
        sleep(5);
      }
      ObjectNode out = obj();
      out.put("host_task_cancelled", cancelled && future.isCancelled());
      out.put("handler_saw_cancel", saw.get());
      return out;
    } finally {
      graph.close();
    }
  }

  // ---- token_release ------------------------------------------------------------------------------------------------

  /** How many cancellation tokens are live in Rust (read through the SDK's loaded library). */
  static long liveTokens() throws Exception {
    return Raw.lib().tokenLiveCount();
  }

  /** Whether the live count returns to `baseline` (the handler workers release their tokens just after a run ends). */
  private static boolean released(long baseline) throws Exception {
    for (int index = 0; index < 400; index++) {
      if (liveTokens() <= baseline) {
        return true;
      }
      sleep(5);
    }
    return false;
  }

  /** A stream of one model answer (or of a failing model). */
  private static Raw.RunnerStream openStream(boolean failing) {
    ModelHandler model = Host.modelHandler(ignored -> {
      if (failing) {
        throw new IllegalStateException("model failed");
      }
      return obj().put("content", "done");
    });
    return Host.openStream(obj().put("user_prompt", "go"), Host.handlers(null, null, model, null), null);
  }

  private static JsonNode tokenRelease(String scenario) throws Exception {
    ObjectNode out = obj();
    if (scenario.equals("close_error")) {
      // There is no client to close first: closing the stream's native handle in Rust makes Rust's close of the stream fail.
      long baseline = liveTokens();
      Raw.RunnerStream stream = openStream(false);
      Host.invoke("handle.close", obj().put("handle", stream.handleId()));
      String code = null;
      try {
        stream.close();
      } catch (IshError error) {
        code = error.getCode();
      }
      boolean again = true;
      try {
        stream.close();
      } catch (RuntimeException error) {
        again = false;
      }
      out.put("released", released(baseline));
      out.put("close_code", code);
      out.put("second_close_ok", again);
      return out;
    }
    long baseline = liveTokens();
    Raw.RunnerStream stream = openStream(scenario.equals("error"));
    try {
      switch (scenario) {
        case "last_event" -> {
          while (stream.next().isPresent()) {
            // drain
          }
        }
        case "result" -> {
          try {
            stream.result();
          } catch (IshError refused) {
            // the result before the end: Rust's refusal (stream_not_finished) is the end of the observation
          }
        }
        default -> {
          try {
            while (stream.next().isPresent()) {
              // drain
            }
          } catch (IshError expected) {
            // the run failed: the end of the stream
          }
        }
      }
      out.put("released", released(baseline));
    } finally {
      stream.close();
    }
    return out;
  }
}
