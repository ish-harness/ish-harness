package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.Agent;
import io.github.ishharness.AgentRunResponse;
import io.github.ishharness.AgentSession;
import io.github.ishharness.AgentStream;
import io.github.ishharness.Context;
import io.github.ishharness.Persistence;
import io.github.ishharness.Fleet;
import io.github.ishharness.FleetOptions;
import io.github.ishharness.ModelChunks;
import io.github.ishharness.StreamEvent;
import io.github.ishharness.Subagent;
import io.github.ishharness.errors.IshError;
import io.github.ishharness.types.AsyncFleetDrainRequest;
import io.github.ishharness.types.AsyncJob;
import io.github.ishharness.ContextOptions;
import io.github.ishharness.PersistenceOptions;
import io.github.ishharness.types.JobUsage;
import io.github.ishharness.types.ModelResponse;
import io.github.ishharness.types.ToolCall;
import io.github.ishharness.types.UsageCounts;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;

/** The 0.2.1 probes: usage across nested runs, attempts on stream chunks, refused chunks. Mirror the Python runner's
 * `_simple_host_subagent_usage`, `_simple_fleet_job_usage`, `_simple_stream_attempts` and `_simple_chunk_refused`. */
final class Coverage021 {
  private Coverage021() {}

  private static ObjectNode obj() {
    return Host.F.objectNode();
  }

  private static JsonNode orNull(JsonNode node) {
    return node == null ? Host.F.nullNode() : node;
  }

  private static String promptOf(JsonNode testCase) {
    JsonNode prompt = testCase.get("user_prompt");
    return prompt != null && prompt.isTextual() ? prompt.asText() : "Return the expected response.";
  }

  /** A host model answer that reports its own prompt tokens (no completion tokens, so total equals prompt). */
  private static ModelResponse usageReply(String content, long promptTokens, ToolCall toolCall) {
    ModelResponse reply = new ModelResponse().withPromptTokens(promptTokens).withCompletionTokens(0L);
    return toolCall != null ? reply.withToolCalls(List.of(toolCall)) : reply.withContent(content);
  }

  private static ObjectNode usageError(IshError error) {
    ObjectNode out = obj();
    out.put("ok", false);
    out.put("code", error.getCode());
    out.set("total_tokens", orNull(error.getRawDetails().get("total_tokens")));
    return out;
  }

  /** The parent delegates once to the host subagent `reviewer` (10 prompt tokens), then answers (10); the subagent's function
   * runs the child as its own Agent with the forwarded `delegation` (7). What the child and the parent report. */
  private static ObjectNode usageParentRun(boolean bounded) {
    ObjectNode child = obj();
    Subagent reviewer = new Subagent("reviewer", "Reviews", (args, cancel) -> {
      Agent agent = new Agent().withName("reviewer").withModelHandler((request, chunks) -> usageReply("child done", 7L, null))
          .withDelegation(args.get("delegation"));
      AgentRunResponse result;
      try {
        result = agent.run(args.path("prepared_prompt").asText());
      } catch (IshError error) {
        child.setAll(usageError(error));
        throw error;
      }
      child.put("ok", true);
      child.put("prompt_tokens", result.getPromptTokens());
      return result.getContent();
    });
    AtomicInteger calls = new AtomicInteger();
    Agent parent = new Agent().withModelHandler((request, chunks) -> {
      if (calls.incrementAndGet() == 1) {
        ObjectNode arguments = obj().put("subagent_name", "reviewer").put("prompt", "Review");
        return usageReply(null, 10L, new ToolCall().withId("call_1").withName("task").withArguments(arguments));
      }
      return usageReply("parent done", 10L, null);
    }).withSubagents(List.of(reviewer));
    if (bounded) {
      parent = parent.withMaxTotalTokens(15L).withOnBudgetExceeded("raise");
    }
    ObjectNode out = obj();
    AgentRunResponse result;
    try {
      result = parent.run("Review the API");
    } catch (IshError error) {
      out.put("error_code", error.getCode());
      out.set("child", child);
      return out;
    }
    out.put("content", result.getContent());
    out.put("prompt_tokens", result.getPromptTokens());
    out.put("total_tokens", result.getTotalTokens());
    out.set("child", child);
    return out;
  }

  /** A host subagent's run counts in the delegating run's totals, and the delegating run's budget bounds it. */
  static JsonNode hostSubagentUsage(JsonNode tc) {
    ObjectNode out = obj();
    out.set("unbounded", usageParentRun(false));
    out.set("bounded", usageParentRun(true));
    return out;
  }

  private static JsonNode usageCounts(UsageCounts counts) {
    if (counts == null) {
      return Host.F.nullNode();
    }
    ObjectNode out = obj();
    out.put("prompt_tokens", counts.getPromptTokens());
    out.put("completion_tokens", counts.getCompletionTokens());
    out.put("reasoning_tokens", counts.getReasoningTokens());
    out.put("total_tokens", counts.getTotalTokens());
    return out;
  }

  private static ObjectNode usageJob(AsyncJob job) {
    JobUsage usage = job == null ? null : job.getUsage();
    ObjectNode out = obj();
    out.put("status", job == null ? null : job.getStatus());
    out.put("result", job == null ? null : job.getResult());
    out.set("total", usage == null ? Host.F.nullNode() : usageCounts(usage.getTotal()));
    out.set("in_launching_run", usage == null ? Host.F.nullNode() : usageCounts(usage.getInLaunchingRun()));
    return out;
  }

  /** GET `<mock>/__signal/<name>` and wait for the answer. */
  static void signal(String name) {
    try {
      java.net.http.HttpRequest request = java.net.http.HttpRequest
          .newBuilder(java.net.URI.create(System.getenv("ISH_CONFORMANCE_MOCK_URL") + "/__signal/" + name))
          .timeout(java.time.Duration.ofSeconds(10)).GET().build();
      java.net.http.HttpClient.newHttpClient().send(request, java.net.http.HttpResponse.BodyHandlers.ofByteArray());
    } catch (java.io.IOException failed) {
      throw new java.io.UncheckedIOException(failed);
    } catch (InterruptedException interrupted) {
      Thread.currentThread().interrupt();
      throw new IllegalStateException(interrupted);
    }
  }

  private static void await(CountDownLatch latch) {
    try {
      latch.await(30, TimeUnit.SECONDS);
    } catch (InterruptedException interrupted) {
      Thread.currentThread().interrupt();
    }
  }

  /** A fleet job whose function runs two nested runs with the job's `delegation` (7, then 5 prompt tokens). Launched by the
   * host outside any run, all of it is the job's own. Launched by a run (its `launch_subagent` tool, from
   * async_fleet.tool_definitions; the run's model is the mock, whose second answer waits `delay_seconds`), the job's first
   * nested run finishes while that run lasts and counts in its totals; the second runs after it returned. */
  static JsonNode fleetJobUsage(JsonNode tc) {
    AtomicBoolean firstDone = new AtomicBoolean(false);
    CountDownLatch parentReturned = new CountDownLatch(1);
    AtomicBoolean gate = new AtomicBoolean(false);
    var carried = new java.util.concurrent.atomic.AtomicReference<JsonNode>(Host.F.nullNode());

    Subagent worker = new Subagent("worker", "Works", (args, cancel) -> {
      JsonNode delegation = args.get("delegation");
      String prompt = args.path("prompt").asText();
      ObjectNode received = obj();
      received.set("depth", orNull(delegation.get("depth")));
      received.set("max_depth", orNull(delegation.get("max_depth")));
      received.set("chain", orNull(delegation.get("chain")));
      carried.set(received);
      new Agent().withName("worker").withModelHandler((request, chunks) -> usageReply("part of 7", 7L, null))
          .withDelegation(delegation).run(prompt);
      firstDone.set(true);
      if (gate.get()) {
        // the mock holds the launching run's last answer until this signal (case: wait_for_signal)
        signal("first_run_done");
        await(parentReturned);
      }
      new Agent().withName("worker").withModelHandler((request, chunks) -> usageReply("part of 5", 5L, null))
          .withDelegation(delegation).run(prompt);
      return "job done";
    });

    ObjectNode outsideForm;
    try (Fleet outside = new Fleet(List.of(worker), new FleetOptions())) {
      var launched = outside.launch("worker", "work");
      outside.drain(new AsyncFleetDrainRequest().withTimeoutSeconds(30.0));
      List<AsyncJob> listed = outside.list();
      AsyncJob got = outside.get(launched.getJob().getJobId());
      outsideForm = usageJob(got);
      outsideForm.put("listed_equals_get", Host.toJson(listed.get(0)).equals(Host.toJson(got)));
    }

    firstDone.set(false);
    gate.set(true);
    ObjectNode insideForm;
    try (Fleet inside = new Fleet(List.of(worker), new FleetOptions())) {
      try {
        JsonNode tools = Host.invoke("async_fleet.tool_definitions", obj().put("handle", io.github.ishharness.internal.Handled.id(inside))).path("tools");
        JsonNode launch = null;
        for (JsonNode tool : tools) {
          if ("launch_subagent".equals(tool.path("name").asText())) {
            launch = tool;
            break;
          }
        }
        ObjectNode modelConfig = obj().put("provider", "openai_chat").put("name", "gpt-4.1")
            .put("base_url", System.getenv("ISH_CONFORMANCE_MOCK_URL")).put("api_key", "conformance-test-key");
        ArrayNode toolList = Host.F.arrayNode();
        toolList.add(launch);
        ObjectNode request = obj();
        request.put("name", "lead");
        request.put("max_depth", 2);
        request.put("user_prompt", promptOf(tc));
        request.set("model_config", modelConfig);
        request.set("tools", toolList);
        JsonNode run = Host.invoke("agent.run", request);
        boolean firstFinishedInRun = firstDone.get();
        parentReturned.countDown();
        inside.drain(new AsyncFleetDrainRequest().withTimeoutSeconds(30.0));
        AsyncJob job = inside.list().get(0);
        insideForm = usageJob(job);
        insideForm.set("parent_prompt_tokens", orNull(run.get("prompt_tokens")));
        insideForm.set("parent_content", orNull(run.get("content")));
        insideForm.put("first_run_finished_while_parent_ran", firstFinishedInRun);
        insideForm.set("delegation", carried.get());
      } finally {
        parentReturned.countDown();
      }
    }
    ObjectNode out = obj();
    out.set("launched_outside_a_run", outsideForm);
    out.set("launched_by_a_run", insideForm);
    return out;
  }

  /** Agent.stream over the mock (the case's provider), whose first streamed answer fails with a retryable error after one
   * chunk and whose retry answers: the token, reasoning and stream_retry events with their attempt. */
  static JsonNode streamAttempts(JsonNode tc) {
    ObjectNode modelConfig = obj().put("provider", tc.hasNonNull("provider") ? tc.get("provider").asText() : "anthropic")
        .put("name", tc.hasNonNull("root_model") ? tc.get("root_model").asText() : "claude-3-5-sonnet")
        .put("base_url", System.getenv("ISH_CONFORMANCE_MOCK_URL")).put("api_key", "conformance-test-key");
    ArrayNode events = Host.F.arrayNode();
    JsonNode content = Host.F.nullNode();
    try (AgentStream stream = new Agent().withModelConfig(modelConfig).stream(promptOf(tc))) {
      for (StreamEvent event : stream) {
        String kind = event.getEventType();
        JsonNode data = Host.toJson(event.getData());
        if ("token".equals(kind) || "reasoning".equals(kind)) {
          ObjectNode entry = obj().put("event_type", kind);
          entry.set("data", data);
          entry.put("attempt", event.getAttempt());
          events.add(entry);
        } else if ("stream_retry".equals(kind)) {
          ObjectNode picked = obj();
          for (String key : List.of("attempt", "reason", "status")) {
            picked.set(key, orNull(data.get(key)));
          }
          ObjectNode entry = obj().put("event_type", kind);
          entry.set("data", picked);
          entry.put("attempt", event.getAttempt());
          events.add(entry);
        } else if ("done".equals(kind)) {
          content = data.isObject() ? orNull(data.get("content")) : Host.F.nullNode();
        }
      }
    }
    ObjectNode out = obj();
    out.set("events", events);
    out.set("content", content);
    return out;
  }

  /** A host model function keeps its chunk sender and answers; a chunk sent after the run ended is refused with
   * chunk_refused, details {status, reason}. */
  static JsonNode chunkRefused(JsonNode tc) {
    List<ModelChunks> kept = new ArrayList<>();
    AgentRunResponse result = new Agent().withModelHandler((request, chunks) -> {
      kept.add(chunks);
      chunks.send("on time");
      return new ModelResponse().withContent("done");
    }).run("go");
    ObjectNode out = obj();
    out.put("content", result.getContent());
    try {
      kept.get(0).send("too late");
    } catch (IshError error) {
      ObjectNode details = obj();
      for (String key : List.of("status", "reason")) {
        details.set(key, orNull(error.getRawDetails().get(key)));
      }
      out.put("code", error.getCode());
      out.set("details", details);
      return out;
    }
    out.putNull("code");
    out.putNull("details");
    return out;
  }

  /** An explicit close() of a handle a live core object names (a Context the session's agent names) closes it at once, while
   * the session is still open: a raw operation on it fails right after. */
  static JsonNode pinnedClose(JsonNode tc) {
    java.nio.file.Path directory;
    try {
      directory = java.nio.file.Files.createTempDirectory("ish-pinned-close-");
    } catch (java.io.IOException failed) {
      throw new java.io.UncheckedIOException(failed);
    }
    ObjectNode modelConfig = obj().put("provider", "openai_chat").put("name", "gpt-4.1")
        .put("base_url", System.getenv("ISH_CONFORMANCE_MOCK_URL")).put("api_key", "conformance-test-key");
    Persistence store = new Persistence(new PersistenceOptions().withPath(directory.resolve("sessions.db").toString()));
    Context context = new Context(new ContextOptions());
    AgentSession session = new Agent().withName("conformance-session").withModelConfig(modelConfig).withPersistence(store)
        .withContext(context).startSession();
    ObjectNode after = obj();
    try {
      String handle = io.github.ishharness.internal.Handled.id(context);
      context.close();
      try {
        Host.invoke("context.list", obj().put("handle", handle));
        after.putNull("code");
        after.putNull("error");
      } catch (Host.InvokeError error) {
        after.put("code", error.code);
        after.put("error", error.message);
      }
    } finally {
      session.close();
      store.close();
    }
    ObjectNode out = obj();
    out.set("context_after_close", after);
    return out;
  }
}
