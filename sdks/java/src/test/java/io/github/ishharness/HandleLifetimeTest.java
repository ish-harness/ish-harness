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
import java.util.concurrent.CountDownLatch;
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
    server = modelServer(() -> {});
    modelConfig = configOf(server);
  }

  /** A loopback model server that streams a `done` reply to every request once `beforeReply` returns. */
  private static HttpServer modelServer(Runnable beforeReply) throws IOException {
    HttpServer started = HttpServer.create(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), 0);
    started.createContext("/", exchange -> {
      exchange.getRequestBody().readAllBytes();
      beforeReply.run();
      String text = "{\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"done\"}}]}";
      String end = "{\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}";
      byte[] body = ("data: " + text + "\n\ndata: " + end + "\n\ndata: [DONE]\n\n").getBytes(StandardCharsets.UTF_8);
      exchange.getResponseHeaders().add("Content-Type", "text/event-stream");
      exchange.sendResponseHeaders(200, body.length);
      exchange.getResponseBody().write(body);
      exchange.close();
    });
    started.start();
    return started;
  }

  /** The model config that names the loopback server. */
  private static Map<String, Object> configOf(HttpServer model) {
    Map<String, Object> config = new LinkedHashMap<>();
    config.put("provider", "openai_chat");
    config.put("name", "fixture");
    config.put("base_url", "http://127.0.0.1:" + model.getAddress().getPort() + "/v1");
    config.put("api_key", "fixture");
    config.put("retry_attempts", 0);
    return config;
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
    handle[0] = io.github.ishharness.internal.Handled.id(context);
    Agent agent = new Agent().withContext(context).withModelConfig(modelConfig);
    watched.add(new WeakReference<>(context));
    watched.add(new WeakReference<>(agent));
    return agent.startSession();
  }

  private static void leaveAfterTheFirstEvent(AgentStream stream) {
    for (StreamEvent event : stream) {
      break;
    }
  }

  @Test
  void aLoopLeftEarlyLeavesTheStreamThatIsStillHeldUsable() {
    AgentStream stream = new Agent().withModelConfig(modelConfig).stream("x");
    leaveAfterTheFirstEvent(stream);
    collectEverything(); // also collects the loop's iterator: what the stream does next must not depend on that
    assertEquals("done", drain(stream));
    stream.close();
    IshError error = assertThrows(IshError.class, stream::next);
    assertEquals("stream_closed", error.getCode());
  }

  @Test
  void aLoopThatReachedTheEndLeavesTheStreamOpenForItsResult() {
    AgentStream stream = new Agent().withModelConfig(modelConfig).stream("x");
    java.util.Iterator<StreamEvent> events = stream.iterator();
    while (events.hasNext()) {
      assertNotNull(events.next());
    }
    assertFalse(events.hasNext(), "the end is the end when it is asked again");
    events = null;
    collectEverything();
    assertEquals("done", stream.result().getContent());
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

  private static Tool toolWithSkills(List<WeakReference<Object>> watched) {
    Skills skills = new Skills();
    watched.add(new WeakReference<>(skills));
    return new Tool("echo", "Echo.", "text: string", (arguments, cancellation) -> "echoed").withSkills(skills);
  }

  @Test
  void theSkillsOfAToolGivenInlineToOneRunAreHeldForIt() {
    List<WeakReference<Object>> watched = new ArrayList<>();
    boolean[] held = new boolean[1];
    new Agent().withModelHandler((request, chunks) -> {
      collectEverything();
      held[0] = watched.get(0).get() != null;
      return new ModelResponse().withContent("done");
    }).run("x", new AgentRunRequest().withTools(List.of(toolWithSkills(watched))));
    assertTrue(held[0], "the skills were collected while the run that was given their tool was going");
    requireCollected(watched);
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
  void aReleasedRunClaimLetsTheRunIdBePreparedAgain() {
    try (Persistence persistence = new Persistence(new PersistenceOptions())) {
      List<EvalCase> cases = List.of(new EvalCase().withId("a").withInput("x"));
      EvalRunPrepareRequest options = new EvalRunPrepareRequest().withPersistence(persistence).withRunId("run-1");
      EvalRunReleaseRequest store = new EvalRunReleaseRequest().withPersistence(persistence);
      try (EvalRun abandoned = Evaluation.prepareRun(cases, options)) {
        assertThrows(IshError.class, () -> Evaluation.prepareRun(cases, options));
        EvalRunReleaseResponse released = Evaluation.releaseRunClaim("run-1", store);
        assertEquals(Boolean.TRUE, released.getReleased());
        assertEquals("run-1", released.getRunId());
        assertEquals(Boolean.FALSE, Evaluation.releaseRunClaim("run-1", store).getReleased(), "nothing is claimed any more");
        Evaluation.prepareRun(cases, options).close();
      }
    }
  }

  @Test
  void closingAContextASessionUsesTakesEffectAtOnce() {
    Context context = new Context(new ContextOptions());
    String handle = io.github.ishharness.internal.Handled.id(context);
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

  private static AgentStream promptOfTemporarySession(Map<String, Object> model, String[] handle, List<WeakReference<Object>> watched) {
    AgentSession session = new Agent().withModelConfig(model).startSession();
    handle[0] = io.github.ishharness.internal.Handled.id(session);
    watched.add(new WeakReference<>(session));
    return session.prompt("x");
  }

  /**
   * A session released by its handle (its object was collected) stays alive until its running turn's prompt stream is read to the end, closed
   * or released. The model holds its reply, so the turn is still running when the session is collected: Rust still has the session then, the
   * stream is read to its end once the reply is let go, and the session closes when the stream is closed.
   */
  @Test
  void aSessionsPromptStreamIsReadToTheEndAfterTheSessionIsUnreachable() throws Exception {
    CountDownLatch asked = new CountDownLatch(1);
    CountDownLatch release = new CountDownLatch(1);
    HttpServer held = modelServer(() -> {
      asked.countDown();
      try {
        release.await(60, TimeUnit.SECONDS);
      } catch (InterruptedException interrupted) {
        Thread.currentThread().interrupt();
      }
    });
    try {
      String[] handle = new String[1];
      List<WeakReference<Object>> watched = new ArrayList<>();
      AgentStream stream = promptOfTemporarySession(configOf(held), handle, watched); // the session is unreachable now: only its running turn keeps it open
      assertTrue(asked.await(20, TimeUnit.SECONDS), "the turn never reached the model");
      requireCollected(watched);
      assertTrue(sessionIsOpen(handle[0]), "the session closed under its running turn");
      release.countDown();
      assertEquals("done", drain(stream));
      stream.close();
      waitSessionClosed(handle[0]);
    } finally {
      release.countDown();
      held.stop(0);
    }
  }

  private static SessionEventStream logOfTemporarySession(String[] handle, List<WeakReference<Object>> watched) {
    AgentSession session = new Agent().withModelConfig(modelConfig).startSession();
    handle[0] = io.github.ishharness.internal.Handled.id(session);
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
    assertEquals(CoreEventKind.SANDBOX_STATE, kinds.get(0));
    assertEquals(CoreEventKind.TURN_START, kinds.get(1));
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
