package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import java.io.File;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.function.Function;
import org.junit.jupiter.api.Test;

/** Mutation probes: with ISH_ABI_MUTATE=&lt;operation&gt; (set in a child JVM) Rust poisons that operation's successful answer,
 * and the generated method's result must then differ from the unmutated result. This is a sample of typed client methods,
 * typed handle methods and facade methods, not every operation. Hand-written test. */
class MutationTest {
  /** Probe name to (operation it exercises, probe). */
  private record Probe(String operation, Function<IshClient, Object> body) {}

  private static final Map<String, Probe> PROBES = new LinkedHashMap<>();

  static {
    PROBES.put("Ops.idGenerate", new Probe("id.generate", ops -> ops.idGenerate()));
    PROBES.put("Ops.abiSchema", new Probe("abi.schema", ops -> ops.abiSchema()));
    PROBES.put("ContextHandle.get", new Probe("context.get", ops -> {
      try (ContextHandle handle = ops.contextCreateHandle()) {
        handle.set(ContextSetRequest.builder().key("k").value("v").build());
        return handle.get(ContextGetRequest.builder().key("k").build());
      }
    }));
    PROBES.put("ContextStore.get", new Probe("context.get", ops -> {
      try (ContextStore store = new ContextStore(ops)) {
        store.set(ContextSetRequest.builder().key("k").value("v").build());
        return store.get(ContextGetRequest.builder().key("k").build());
      }
    }));
    PROBES.put("ContextStore.set", new Probe("context.set", ops -> {
      try (ContextStore store = new ContextStore(ops)) {
        return store.set(ContextSetRequest.builder().key("k").value("v").build());
      }
    }));
    PROBES.put("ContextStore.has", new Probe("context.has", ops -> {
      try (ContextStore store = new ContextStore(ops)) {
        store.set(ContextSetRequest.builder().key("k").value("v").build());
        return store.has(ContextHasRequest.builder().key("k").build());
      }
    }));
    PROBES.put("ContextStore.list", new Probe("context.list", ops -> {
      try (ContextStore store = new ContextStore(ops)) {
        store.set(ContextSetRequest.builder().key("k").value("v").build());
        return store.list();
      }
    }));
    PROBES.put("PersistenceStore.flush", new Probe("persistence.flush", ops -> {
      try (PersistenceStore store = new PersistenceStore(ops)) {
        return store.flush();
      }
    }));
    PROBES.put("PersistenceStore.listTraces", new Probe("persistence.trace.list", ops -> {
      try (PersistenceStore store = new PersistenceStore(ops)) {
        store.startTrace(PersistenceTraceStartRequest.builder().traceId("t1").agentName("a").inputPrompt("p").build());
        return store.listTraces();
      }
    }));
  }

  /** Child JVM entry point: prints the probe's result as JSON. */
  public static void main(String[] args) {
    try (IshClient ops = new IshClient()) {
      System.out.println("RESULT=" + IshJson.text(PROBES.get(args[0]).body().apply(ops)));
    }
  }

  private static String run(String probe, String mutate) throws Exception {
    String java = new File(System.getProperty("java.home"), "bin/java").getPath();
    ProcessBuilder builder = new ProcessBuilder(java, "--enable-native-access=ALL-UNNAMED", "-cp", System.getProperty("java.class.path"),
        MutationTest.class.getName(), probe).redirectErrorStream(true);
    if (mutate != null) builder.environment().put("ISH_ABI_MUTATE", mutate);
    Process process = builder.start();
    String output = new String(process.getInputStream().readAllBytes());
    assertEquals(0, process.waitFor(), output);
    String result = output.lines().filter(l -> l.startsWith("RESULT=")).findFirst().orElseThrow(() -> new AssertionError(output));
    return result.replaceAll("\"(timestamp|start_time|end_time|created_at|updated_at)\":[0-9.E+-]+", "\"$1\":0"); // wall-clock members differ per run
  }

  @Test
  void poisonedAnswersChangeEveryProbedResult() throws Exception {
    for (var entry : PROBES.entrySet()) {
      String name = entry.getKey(), operation = entry.getValue().operation();
      String clean = run(name, null);
      String again = run(name, null);
      if (name.equals("Ops.idGenerate")) assertNotEquals(clean, again, "ids are unique"); // the clean result is not stable, so check the shape
      else assertEquals(clean, again, name + " is not deterministic, so a mutation cannot be told apart");
      String poisoned = run(name, operation);
      assertNotEquals(clean, poisoned, name + ": poisoning " + operation + " did not change the result");
    }
  }
}
