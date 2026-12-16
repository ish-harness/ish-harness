package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.*;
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
    return null;
  }

  // ---- a workflow graph run over one handler --------------------------------------------------------------------------

  /** A graph run: a typed request over a fresh in-memory persistence. */
  private static final class Graph {
    final DurableWorkflow workflow;
    final String handle;
    final WorkflowGraphRunRequest request;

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
      this.workflow = DurableWorkflow.borrow(Host.client(), handle, new DurableWorkflowOptions());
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
      this.workflow = DurableWorkflow.borrow(Host.client(), handle, new DurableWorkflowOptions());
      this.request = typedRequest(workflowId, obj(), graph);
    }

    private static String store() {
      return Host.callEnvelope("persistence.create", obj().put("mode", "Memory")).path("data").path("handle").asText();
    }

    private static WorkflowGraphRunRequest typedRequest(String workflowId, ObjectNode state, ObjectNode graph) {
      ObjectNode body = obj().put("workflow_id", workflowId);
      body.set("initial_state", state);
      body.set("graph", graph);
      return Host.typed(WorkflowGraphRunRequest.class, body);
    }

    void close() {
      Host.callEnvelope("handle.close", obj().put("handle", handle));
    }
  }

  /** The code of the error a graph run raised, or null when it succeeded. */
  private static String codeOf(Throwable error) {
    Throwable cause = error instanceof CompletionException && error.getCause() != null ? error.getCause() : error;
    return cause instanceof IshException ish ? ish.code.orElse(null) : cause.getClass().getSimpleName();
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
      try (AsyncDelegationFleet fleet = Host.client().openAsyncFleet(Host.typed(AsyncJobsOpenFleetRequest.class, open), Map.of("worker", probe))) {
        for (int index = 0; index < items; index++) {
          fleet.launch(Host.typed(AsyncFleetLaunchRequest.class, obj().put("subagent_name", "worker").put("prompt", "p" + index)));
        }
        fleet.drain(Host.typed(AsyncFleetDrainRequest.class, obj().put("timeout_seconds", 30)));
        Long reported = fleet.opened().getMaxConcurrency();
        out.put("reported_bound", reported == null ? null : reported);
      }
    } else {
      Graph graph = new Graph("overlap_" + call, "probe", items);
      try {
        if (call.equals("blocking")) {
          graph.workflow.runGraph(graph.request, Map.of("probe", probe), null, null);
        } else {
          graph.workflow.runGraphAsync(graph.request, Map.of("probe", probe), null, null).join();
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
    ToolHandler poll = ToolHandler.blocking((name, arguments, cancel) -> {
      outer.cancel();
      long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
      while (!cancel.isCancelled() && System.nanoTime() < deadline) {
        sleep(5);
      }
      observed.set(cancel.isCancelled());
      return arguments;
    });
    Graph graph = new Graph("cancel_poll", "poll", "after", true);
    String code = null;
    try {
      if (call.equals("blocking")) {
        graph.workflow.runGraph(graph.request, Map.of("poll", poll, "after", ToolHandler.blocking((name, arguments, cancel) -> Host.F.objectNode().put("ok", 1))), null, outer);
      } else {
        graph.workflow.runGraphAsync(graph.request, Map.of("poll", poll, "after", ToolHandler.blocking((name, arguments, cancel) -> Host.F.objectNode().put("ok", 1))), null, outer).join();
      }
    } catch (RuntimeException error) {
      code = codeOf(error);
    } finally {
      graph.close();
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
    // handler as asynchronous; Rust refuses it through ish_ffi_callback_reject_async.
    ToolHandler handler = ToolHandler.asynchronous((name, arguments, cancel) -> {
      invoked.set(true);
      return CompletableFuture.completedFuture(arguments);
    });
    Graph graph = new Graph("async_refusal", "later", 0);
    String code = null;
    try {
      graph.workflow.runGraph(graph.request, Map.of("later", handler), null, null);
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
      CompletableFuture<WorkflowGraphRunResponse> future = graph.workflow.runGraphAsync(graph.request, Map.of("wait", wait), null, new Cancellation());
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
    java.lang.reflect.Method load = Class.forName("io.github.ishharness.Kernel").getDeclaredMethod("load", String.class);
    load.setAccessible(true);
    Object library = load.invoke(null, (String) null);
    java.lang.reflect.Method count = library.getClass().getDeclaredMethod("tokenLiveCount");
    count.setAccessible(true);
    return (long) count.invoke(library);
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

  /** A stream of one model answer (or of a failing model) on `client`. */
  private static AgentStream openStream(IshClient client, boolean failing) {
    ModelHandler model = Host.modelHandler(ignored -> {
      if (failing) {
        throw new IllegalStateException("model failed");
      }
      return obj().put("content", "done");
    });
    return client.agentStream(Host.agentRequest(obj().put("user_prompt", "go")), Host.handlers(null, null, model, null), null);
  }

  private static JsonNode tokenRelease(String scenario) throws Exception {
    ObjectNode out = obj();
    if (scenario.equals("close_error")) {
      IshClient second = IshClient.open(new ClientOptions());
      long baseline = liveTokens();
      AgentStream stream = openStream(second, false);
      second.close();
      String code = null;
      try {
        stream.close();
      } catch (IshException error) {
        code = error.code.orElse(null);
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
    AgentStream stream = openStream(Host.client(), scenario.equals("error"));
    try {
      switch (scenario) {
        case "last_event" -> {
          while (stream.next().isPresent()) {
            // drain
          }
        }
        case "result" -> stream.result();
        default -> {
          try {
            while (stream.next().isPresent()) {
              // drain
            }
          } catch (IshException expected) {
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
