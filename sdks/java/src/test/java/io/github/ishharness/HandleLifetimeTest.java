package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.fasterxml.jackson.databind.node.ObjectNode;
import com.sun.net.httpserver.HttpServer;
import io.github.ishharness.errors.IshError;
import io.github.ishharness.internal.Wire;
import io.github.ishharness.types.*;
import java.io.IOException;
import java.lang.ref.WeakReference;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.TimeUnit;
import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;

/**
 * An object the SDK no longer refers to is released to Rust when it is garbage collected (`handle.release`); Rust keeps it for as long as the core uses it.
 * The model is a loopback HTTP server (a session turn is served by Rust's own model), no provider is involved.
 */
class HandleLifetimeTest {
  private static HttpServer server;
  private static Map<String, Object> modelConfig;

  @BeforeAll
  static void startModel() throws IOException {
    server = HttpServer.create(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), 0);
    server.createContext("/", exchange -> {
      exchange.getRequestBody().readAllBytes();
      String text = "{\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"done\"}}]}";
      String end = "{\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}";
      byte[] body = ("data: " + text + "\n\ndata: " + end + "\n\ndata: [DONE]\n\n").getBytes(StandardCharsets.UTF_8);
      exchange.getResponseHeaders().add("Content-Type", "text/event-stream");
      exchange.sendResponseHeaders(200, body.length);
      exchange.getResponseBody().write(body);
      exchange.close();
    });
    server.start();
    modelConfig = new LinkedHashMap<>();
    modelConfig.put("provider", "openai_chat");
    modelConfig.put("name", "fixture");
    modelConfig.put("base_url", "http://127.0.0.1:" + server.getAddress().getPort() + "/v1");
    modelConfig.put("api_key", "fixture");
    modelConfig.put("retry_attempts", 0);
  }

  @AfterAll
  static void stopModel() {
    server.stop(0);
  }

  static void collectEverything() {
    for (int i = 0; i < 5; i++) {
      System.gc();
      try {
        Thread.sleep(40);
      } catch (InterruptedException interrupted) {
        Thread.currentThread().interrupt();
      }
    }
  }

  /** Runs the collector and fails unless every watched object was reclaimed: a lifetime test whose objects were never collected would prove nothing. */
  static void requireCollected(List<WeakReference<Object>> watched) {
    for (int round = 0; round < 10 && watched.stream().anyMatch(ref -> ref.get() != null); round++) {
      collectEverything();
    }
    assertTrue(watched.stream().allMatch(ref -> ref.get() == null), "an object the test made unreachable was not collected: the test would prove nothing");
  }

  /** Whether Rust still has the context behind `handle` (asked by the handle id, past the SDK object). */
  private static boolean coreContextIsOpen(String handle) {
    ObjectNode request = Wire.object();
    request.put("handle", handle);
    request.put("key", "k");
    try {
      Ish.call("context.get", request);
    } catch (IshError error) {
      assertTrue(error.getMessage().contains("Invalid context handle"), error.getMessage());
      return false;
    }
    return true;
  }

  private static String drain(AgentStream stream) {
    int events = 0;
    for (StreamEvent event : stream) {
      events++;
    }
    assertTrue(events > 0, "the stream delivered its events");
    return stream.result().getContent();
  }

  private static AgentSession sessionOfTemporaryAgent(String[] handle, List<WeakReference<Object>> watched) {
    Context context = new Context(new ContextOptions());
    handle[0] = context.handleId();
    Agent agent = new Agent().withContext(context).withModelConfig(modelConfig);
    watched.add(new WeakReference<>(context));
    watched.add(new WeakReference<>(agent));
    return agent.startSession();
  }

  @Test
  void aSessionPromptedAfterItsAgentAndContextAreUnreachableStillWorks() {
    String[] handle = new String[1];
    List<WeakReference<Object>> watched = new ArrayList<>();
    AgentSession session = sessionOfTemporaryAgent(handle, watched); // the agent and the context are unreachable now: only Rust's session refers to the context
    requireCollected(watched);
    assertTrue(coreContextIsOpen(handle[0]), "the session still uses the context: Rust kept it past the release");
    for (int turn = 0; turn < 2; turn++) {
      AgentStream stream = session.prompt("x");
      collectEverything();
      assertEquals("done", drain(stream));
      assertTrue(coreContextIsOpen(handle[0]));
    }
    session.close();
    collectEverything();
    assertFalse(coreContextIsOpen(handle[0]), "the last user of the released handle ended: Rust closed it");
  }

  private static AgentStream streamOfTemporaryAgent(List<WeakReference<Object>> watched) {
    Context context = new Context(new ContextOptions());
    Agent agent = new Agent().withContext(context).withModelHandler((request, chunks) -> new ModelResponse().withContent("done"));
    watched.add(new WeakReference<>(context));
    watched.add(new WeakReference<>(agent));
    return agent.stream("x");
  }

  @Test
  void aStreamOfADroppedAgentIsConsumedLater() {
    List<WeakReference<Object>> watched = new ArrayList<>();
    AgentStream stream = streamOfTemporaryAgent(watched); // the agent and the context it borrows are unreachable now
    requireCollected(watched);
    assertEquals("done", drain(stream));
    stream.close();
  }

  private static EvalRun runOfTemporaryPersistence(List<WeakReference<Object>> watched) {
    Persistence persistence = new Persistence(new PersistenceOptions());
    watched.add(new WeakReference<>(persistence));
    return Evaluation.prepareRun(List.of(new EvalCase().withId("sum").withInput("2+2").withExpectedOutputContains("4")), new EvalRunPrepareRequest().withPersistence(persistence).withRunId("run-1"));
  }

  @Test
  void anEvalRunWorksAfterItsPersistenceIsUnreachable() {
    List<WeakReference<Object>> watched = new ArrayList<>();
    try (EvalRun run = runOfTemporaryPersistence(watched)) {
      requireCollected(watched);
      assertEquals(Boolean.TRUE, run.finish(new EvalRunFinishRequest().withStatus(TerminalStatus.FAILED)).getReleased(), "releasing the claim goes through the persistence handle");
    }
  }

  @Test
  void closingAContextASessionUsesTakesEffectAtOnce() {
    Context context = new Context(new ContextOptions());
    String handle = context.handleId();
    AgentSession session = new Agent().withContext(context).withModelConfig(modelConfig).startSession();
    assertTrue(coreContextIsOpen(handle));
    context.close();
    assertFalse(coreContextIsOpen(handle), "an explicit close is handle.close: at once");
    IshError error = assertThrows(IshError.class, () -> context.get("k"));
    assertEquals("handle_closed", error.getCode());
    assertNotNull(session);
    session.close();
  }

  /** Whether Rust still serves the session behind `handle` (asked by the handle id, past the SDK object). */
  private static boolean sessionIsOpen(String handle) {
    ObjectNode request = Wire.object();
    request.put("handle", handle);
    try {
      Ish.call("session.config", request);
    } catch (IshError error) {
      return false;
    }
    return true;
  }

  private static void waitSessionClosed(String handle) {
    long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(15);
    while (sessionIsOpen(handle)) {
      assertTrue(System.nanoTime() < deadline, "the released session never closed");
      collectEverything();
    }
  }

  private static AgentStream promptOfTemporarySession(String[] handle, List<WeakReference<Object>> watched) {
    AgentSession session = new Agent().withModelConfig(modelConfig).startSession();
    handle[0] = session.handleId();
    watched.add(new WeakReference<>(session));
    return session.prompt("x");
  }

  @Test
  void aSessionsPromptStreamIsReadToTheEndAfterTheSessionIsUnreachable() {
    String[] handle = new String[1];
    List<WeakReference<Object>> watched = new ArrayList<>();
    AgentStream stream = promptOfTemporarySession(handle, watched); // the session is unreachable now: only its turn keeps it open
    requireCollected(watched);
    assertEquals("done", drain(stream));
    stream.close();
    waitSessionClosed(handle[0]);
  }

  private static SessionEventStream logOfTemporarySession(String[] handle, List<WeakReference<Object>> watched) {
    AgentSession session = new Agent().withModelConfig(modelConfig).startSession();
    handle[0] = session.handleId();
    watched.add(new WeakReference<>(session));
    try (AgentStream turn = session.prompt("x")) {
      drain(turn);
    }
    return session.events(new SessionEventsRequest().withAfterSequence(0L));
  }

  @Test
  void aSessionsEventStreamIsReadAfterTheSessionIsUnreachable() {
    String[] handle = new String[1];
    List<WeakReference<Object>> watched = new ArrayList<>();
    SessionEventStream log = logOfTemporarySession(handle, watched); // the session is unreachable now: only its log keeps it open
    requireCollected(watched);
    List<CoreEventKind> kinds = new ArrayList<>();
    for (CoreEvent event : log) {
      kinds.add(event.getKind());
      assertTrue(sessionIsOpen(handle[0]), "the session closed while its log was read");
      if (CoreEventKind.TURN_END.equals(event.getKind())) {
        break;
      }
    }
    assertEquals(CoreEventKind.TURN_START, kinds.get(0));
    assertEquals(CoreEventKind.TURN_END, kinds.get(kinds.size() - 1));
    log.close();
    waitSessionClosed(handle[0]);
  }

  @Test
  void aSessionTurnRegistersNoHostSession() throws Exception {
    AgentSession session = new Agent().withModelConfig(modelConfig).startSession();
    try {
      int before = GlueTest.liveSessions();
      for (int turn = 0; turn < 3; turn++) {
        try (AgentStream stream = session.prompt("x")) {
          drain(stream);
        }
      }
      assertEquals(before, GlueTest.liveSessions(), "a session turn's stream left a host session registered");
    } finally {
      session.close();
    }
  }
}
