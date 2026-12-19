package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.Agent;
import io.github.ishharness.AgentRunResponse;
import io.github.ishharness.Fleet;
import io.github.ishharness.Persistence;
import io.github.ishharness.Sandbox;
import io.github.ishharness.Subagent;
import io.github.ishharness.Tool;
import io.github.ishharness.errors.IshError;
import io.github.ishharness.types.*;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HexFormat;
import java.util.List;
import java.util.Map;

final class Coverage020 {
  private static Agent make(Persistence persistence, List<String> seen, List<String> calls) {
    return new Agent().withName("assistant").withPersistence(persistence)
        .withTools(List.of(new Tool("echo", "Execute an approved action.", "value: string", (args, cancel) -> {
          String value = args.path("value").asText();
          calls.add(value);
          return value;
        }).withRequiresApproval(true)))
        .withModelHandler((request, chunks) -> {
          if (seen.isEmpty()) {
            for (ChatMessage m : request.getMessages()) {
              if (!"system".equals(m.getRole())) seen.add(m.getRole() + ":" + m.getContent());
            }
          }
          if (request.getMessages().stream().anyMatch(m -> "tool".equals(m.getRole())))
            return new ModelResponse().withContent("done");
          return new ModelResponse().withToolCalls(List.of(new ToolCall().withId("call-1").withName("echo")
              .withArguments(com.fasterxml.jackson.databind.node.JsonNodeFactory.instance.objectNode().put("value", "approved"))));
        });
  }

  static JsonNode runOptions(JsonNode tc) {
    try { return runOptionsWithFiles(tc); } catch (java.io.IOException e) { throw new java.io.UncheckedIOException(e); }
  }

  private static JsonNode runOptionsWithFiles(JsonNode tc) throws java.io.IOException {
    Path dir = Files.createTempDirectory("ish-run-options-");
    List<String> seen = new ArrayList<>(), calls = new ArrayList<>();
    try (Persistence first = new Persistence().withPath(dir.resolve("first.db").toString());
         Persistence second = new Persistence().withPath(dir.resolve("second.db").toString())) {
      AgentRunRequest options = Host.typed(AgentRunRequest.class, tc.path("run_options")).withResumeCheckpoint((Boolean)null);
      AgentRunResponse result = make(first, seen, calls).run(tc.path("user_prompt").asText(), options);
      boolean rejected = false;
      try {
        make(second, new ArrayList<>(), new ArrayList<>()).run(tc.path("user_prompt").asText(),
            Host.typed(AgentRunRequest.class, tc.path("run_options")).withResumeCheckpoint(true));
      } catch (IshError e) {
        rejected = e.getMessage().contains("has no checkpoint to resume");
      }
      return Host.toJson(Map.of("content", result.getContent(), "tool_calls", calls.size(), "tool_arguments", calls,
          "provider_messages", seen, "trace_id", result.getTraceId(), "resume_without_checkpoint_rejected", rejected));
    } finally {
      try (var files = Files.list(dir)) {
        for (Path file : files.toList()) Files.deleteIfExists(file);
      }
      Files.deleteIfExists(dir);
    }
  }

  private static Fleet fleet() {
    return new Fleet(List.of(new Subagent("researcher", "Researches a topic.",
        (args, cancel) -> "Notes on " + args.path("prompt").asText())));
  }

  private static Map<String,Object> form(AsyncFleetDrainResponse d, List<AsyncJob> jobs) {
    return Map.of("idle", d.getIdle(), "running", d.getRunning(), "statuses", jobs.stream().map(AsyncJob::getStatus).toList(),
        "results", jobs.stream().map(AsyncJob::getResult).toList());
  }

  static JsonNode fleetDrain(JsonNode tc) {
    String prompt = tc.path("user_prompt").asText();
    try (Fleet blocking = fleet(); Fleet asynchronous = fleet()) {
      blocking.launch("researcher", prompt);
      var b = form(blocking.drain(), blocking.list());
      asynchronous.launchAsync("researcher", prompt).join();
      var d = asynchronous.drainAsync().join();
      var a = form(d, asynchronous.listAsync().join());
      return Host.toJson(Map.of("blocking", b, "asynchronous", a));
    }
  }

  static JsonNode wasi(JsonNode tc) {
    try (Sandbox sandbox = new Sandbox()) {
      var profile = Map.of("required_isolation", "runtime", "limits",
          Map.of("wall_time_ms", 1000, "memory_bytes", 131072, "output_bytes", 64));
      var r = sandbox.runWasiModule(HexFormat.of().parseHex(tc.path("module_hex").asText()),
          new SandboxWasmExecuteRequest().withProfile(profile).withFuelLimit(100000));
      return Host.toJson(Map.of("exit_code", r.getExitCode(), "timed_out", r.getTimedOut(),
          "output_truncated", r.getOutputTruncated(), "stdout_hex", HexFormat.of().formatHex(r.getStdout()),
          "stderr_hex", HexFormat.of().formatHex(r.getStderr())));
    }
  }
}
