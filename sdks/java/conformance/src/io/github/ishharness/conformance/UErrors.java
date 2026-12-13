package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.JsonNodeFactory;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.*;
import java.math.BigInteger;
import java.util.List;
import java.util.Map;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;

/** The Java runner's probes of the error, streaming and cancellation contract (u-errors), through the public SDK surface: each
 * returns the `<kind>_results` value the Rust runner's probes (sdks/conformance/rust/src/uerrors.rs) return. The host model is
 * a scripted model provider: call 1 asks for one tool call with {"value": "x"}, call 2 answers "done". */
final class UErrors {
  private static final ObjectMapper JSON = new ObjectMapper();

  private UErrors() {}

  /** The catalogue type of an SDK error object: its class without the Exception suffix; IshError for the base class. */
  static String errorType(Throwable error) {
    if (!(error instanceof IshException)) return null;
    String name = error.getClass().getSimpleName();
    return error.getClass() == IshException.class ? "IshError" : name.substring(0, name.length() - "Exception".length());
  }

  private static JsonNode parameters() {
    ObjectNode schema = JSON.createObjectNode().put("type", "object");
    schema.putObject("properties").putObject("value").put("type", "string");
    return schema;
  }

  // A request with one host tool and the scripted host model; calls counts the model calls.
  private static IshClient.AgentRequest request(String tool, IshClient.CancellableToolHandler handler, AtomicInteger calls) {
    return new IshClient.AgentRequest("go")
        .addTool(new IshClient.Tool(tool).description("probe tool").parameters(parameters()).execute(handler))
        .modelProvider(JsonModels.json(model -> {
          int call = calls.getAndIncrement();
          ObjectNode response = JSON.createObjectNode();
          if (call == 0) {
            ObjectNode toolCall = response.putArray("tool_calls").addObject().put("id", "call_1").put("name", tool);
            toolCall.putObject("arguments").put("value", "x");
          } else {
            response.put("content", "done");
          }
          return response;
        }));
  }

  /** host_tool_approval: a host tool throws the SDK's ApprovalRequiredException with details {reason: "needs sign-off"}. */
  static JsonNode hostToolApproval(IshClient ish) {
    ApprovalRequiredException thrown =
        new ApprovalRequiredException("needs sign-off", JSON.createObjectNode().put("reason", "needs sign-off"));
    try {
      ish.run(request("ship", (arguments, token) -> {
        throw thrown;
      }, new AtomicInteger()));
      return JSON.createObjectNode().put("error_type", (String) null);
    } catch (IshException error) {
      return JSON.createObjectNode().put("error_type", errorType(error)).put("code", error.code()).put("message", error.getMessage())
          .put("cause_is_original", error.getCause() == thrown);
    }
  }

  /** stream_pull: a streamed run with one tool call starts at the first pull; an early stop closes the stream and the run ends
   * without an error raised. */
  static JsonNode streamPull(IshClient ish) throws Exception {
    AtomicInteger calls = new AtomicInteger();
    ArrayNode types = JSON.createArrayNode();
    int before;
    try (IshClient.AgentStream stream = ish.stream(request("lookup", (arguments, token) -> "found", calls))) {
      Thread.sleep(100);
      before = calls.get();
      for (StreamEvent event : stream) types.add(event.eventType());
    }
    IshClient.AgentStream slow = ish.stream(request("lookup", (arguments, token) -> {
      Thread.sleep(200);
      return "slow";
    }, new AtomicInteger()));
    int seen = 0;
    String error = null;
    boolean stopped = false;
    try {
      slow.next();
      seen = 1;
      slow.close();
      stopped = true;
    } catch (RuntimeException failure) {
      error = failure.getMessage();
    }
    ObjectNode early = JSON.createObjectNode().put("events_seen", seen).put("error", error).put("run_stopped", stopped);
    ObjectNode out = JSON.createObjectNode().put("model_calls_before_first_pull", before);
    out.set("event_types", types);
    out.set("early_stop", early);
    return out;
  }

  /** cancel_code: a host tool blocks until its own cancellation fires; the caller cancels mid-run. */
  static JsonNode cancelCode(IshClient ish) throws Exception {
    AtomicBoolean started = new AtomicBoolean();
    AtomicBoolean saw = new AtomicBoolean();
    IshClient.CancellationToken token = new IshClient.CancellationToken();
    Thread canceller = Thread.ofVirtual().start(() -> {
      for (int i = 0; i < 1000 && !started.get(); i++) sleep(5);
      sleep(50);
      token.cancel();
    });
    ObjectNode out = JSON.createObjectNode();
    try {
      ish.run(request("wait_for_cancel", (arguments, own) -> {
        started.set(true);
        try {
          for (int i = 0; i < 1000 && !own.isCancelled(); i++) Thread.sleep(10);
        } catch (InterruptedException interrupted) {
          // the kernel interrupts a request Rust abandons
        }
        saw.set(own.isCancelled());
        return "late";
      }, new AtomicInteger()), token);
      out.putNull("code").putNull("error_type");
    } catch (IshException error) {
      out.put("code", error.code()).put("error_type", errorType(error));
    }
    canceller.join();
    out.put("tool_saw_cancel", saw.get());
    IshClient.CancellationToken cancelled = new IshClient.CancellationToken();
    cancelled.cancel();
    try {
      ish.run(request("lookup", (arguments, own) -> "found", new AtomicInteger()), cancelled);
      out.putNull("precancelled_code");
    } catch (IshException error) {
      out.put("precancelled_code", error.code());
    }
    return out;
  }

  private static void sleep(long millis) {
    try {
      Thread.sleep(millis);
    } catch (InterruptedException interrupted) {
      Thread.currentThread().interrupt();
    }
  }

  /** workflow_pending_raise: a sequence step needing approval, by default and with raise_on_pending_approval. */
  static JsonNode workflowPendingRaise(IshClient ish) {
    IshClient ops = ish;
    String handle = ops.persistenceCreate(PersistenceCreateRequest.builder().mode(PersistenceCreateRequestMode.MEMORY).build()).handle();
    try {
      JsonNode pending = sequence(ops, handle, "u_errors_pending_default", false);
      ObjectNode out = JSON.createObjectNode().put("default_status", pending.path("status").asText());
      try {
        sequence(ops, handle, "u_errors_pending_raise", true);
        out.putNull("raise");
      } catch (IshException error) {
        out.putObject("raise").put("code", error.code()).put("error_type", errorType(error)).put("message", error.getMessage());
      }
      return out;
    } finally {
      ops.invoke("handle.close", Map.of("handle", handle));
    }
  }

  private static JsonNode sequence(IshClient ops, String handle, String workflowId, boolean raise) {
    Map<String, Object> step = Map.of("name", "gate", "handler_id", "gate", "durable", true, "requires_approval", true);
    Map<String, Object> request = Map.of("handle", handle, "workflow_id", workflowId, "initial_state", Map.of("n", 0),
        "steps", List.of(step), "raise_on_pending_approval", raise);
    return ops.workflowSequenceRunHandlers(request, Map.of(), (name, input) -> input);
  }

  /** event_bus_wait: a poll waiting on an empty subscription, cancelled mid-wait. */
  static JsonNode eventBusWait(IshClient ish) {
    IshClient ops = ish;
    String bus = ops.eventsCreate().handle();
    try {
      String subscription = ops.eventsSubscribe(EventsSubscribeRequest.builder().handle(bus).build()).subscription();
      Cancellation cancellation = new Cancellation();
      Thread canceller = Thread.ofVirtual().start(() -> {
        sleep(100);
        cancellation.cancel();
      });
      String code = null;
      try {
        ops.eventsPoll(EventsPollRequest.builder().subscription(subscription).waitMs(10_000L).build(), cancellation);
      } catch (IshException error) {
        code = error.code();
      }
      try {
        canceller.join();
      } catch (InterruptedException interrupted) {
        Thread.currentThread().interrupt();
      }
      return JSON.createObjectNode().put("code", code);
    } finally {
      ops.invoke("handle.close", Map.of("handle", bus));
    }
  }

  /** json_numbers: an integer beyond 2^53 through an untyped field (an event payload), and a payload with NaN. */
  static JsonNode jsonNumbers(IshClient ish) {
    IshClient ops = ish;
    String bus = ops.eventsCreate().handle();
    try {
      String subscription = ops.eventsSubscribe(EventsSubscribeRequest.builder().handle(bus).build()).subscription();
      ObjectNode payload = JsonNodeFactory.instance.objectNode().put("n", new BigInteger("9007199254740993"));
      ops.eventsPublish(EventsPublishRequest.builder().handle(bus).topic("n").payload(payload).build());
      List<String> messages = ops.eventsPoll(EventsPollRequest.builder().subscription(subscription).build()).messages();
      boolean exact = !messages.isEmpty() && messages.get(0) != null && messages.get(0).contains("9007199254740993");
      ObjectNode nan = JSON.createObjectNode();
      try {
        ops.eventsPublish(EventsPublishRequest.builder().handle(bus).topic("n").payload(Map.of("n", Double.NaN)).build());
        nan.putNull("code").putNull("message");
      } catch (IshException error) {
        nan.put("code", error.code()).put("message", error.getMessage());
      }
      ObjectNode out = JSON.createObjectNode().put("big_integer_exact", exact);
      out.set("nan", nan);
      return out;
    } finally {
      ops.invoke("handle.close", Map.of("handle", bus));
    }
  }
}
