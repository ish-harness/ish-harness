package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.Objects;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Function;

/** Rust-backed approval planning, revision-bound claims, progress saves, and finalization. */
public final class ApprovalResumeSupport {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String persistenceHandle;
  private final TransactionalSideEffectSupport sideEffects;

  /**
   * Creates approval-resume support bound to a persistence handle.
   *
   * @param client shared runtime client
   * @param persistenceHandle persistence handle
   */
  public ApprovalResumeSupport(IshClient client, String persistenceHandle) {
    this.client = Objects.requireNonNull(client, "client");
    if (persistenceHandle == null || persistenceHandle.isBlank())
      throw new IllegalArgumentException("persistenceHandle is required");
    this.persistenceHandle = persistenceHandle;
    this.sideEffects = new TransactionalSideEffectSupport(client, persistenceHandle);
  }

  /**
   * Claims a saved approval snapshot using its current revision and approves it.
   *
   * @param snapshotId snapshot identifier
   * @return the claimed approval session
   */
  public Session begin(String snapshotId) {
    return begin(snapshotId, null, true, null);
  }

  /**
   * Claims a saved snapshot with an optional revision check and reviewer feedback.
   *
   * @param snapshotId snapshot identifier
   * @param expectedRevision expected snapshot revision
   * @param approved whether the action is approved
   * @param feedback optional reviewer feedback
   * @return the claimed approval session
   */
  public Session begin(
      String snapshotId, Long expectedRevision, boolean approved, String feedback) {
    ObjectNode request =
        JSON.createObjectNode()
            .put("handle", persistenceHandle)
            .put("snapshot_id", snapshotId)
            .put("approved", approved);
    if (expectedRevision != null) request.put("expected_revision", expectedRevision);
    if (feedback != null) request.put("feedback", feedback);
    JsonNode result = client.invoke("approval.resume.begin", request);
    return new Session(
        result.path("snapshot").deepCopy(),
        result.path("plan").deepCopy(),
        result.path("revision").asLong(),
        result.path("claim_token").asText());
  }

  /**
   * Saves updated conversation history while retaining the active resume claim.
   *
   * @param session active resume session
   * @param history resume history
   */
  public void saveProgress(Session session, ArrayNode history) {
    Objects.requireNonNull(session, "session");
    Objects.requireNonNull(history, "history");
    ObjectNode request =
        JSON.createObjectNode()
            .put("handle", persistenceHandle)
            .put("snapshot_id", session.plan.path("snapshot_id").asText())
            .put("expected_revision", session.revision)
            .put("claim_token", session.claimToken)
            .put("approved", session.plan.path("approved").asBoolean(true));
    request.set("history", history.deepCopy());
    JsonNode result = client.invoke("approval.resume.save_progress", request);
    if (!result.path("saved").asBoolean())
      throw new IshClient.IshException("Approval snapshot changed or resume claim was lost");
    session.revision = result.path("revision").asLong();
    session.snapshot = result.path("snapshot").deepCopy();
  }

  /**
   * Finalizes a successfully resumed approval session.
   *
   * @param session active resume session
   */
  public void finish(Session session) {
    finish(session, "completed");
  }

  /**
   * Finalizes a session with either completed or uncertain status.
   *
   * @param session active resume session
   * @param status final status
   */
  public void finish(Session session, String status) {
    Objects.requireNonNull(session, "session");
    JsonNode result =
        client.invoke(
            "approval.resume.finish",
            JSON.createObjectNode()
                .put("handle", persistenceHandle)
                .put("snapshot_id", session.plan.path("snapshot_id").asText())
                .put("claim_token", session.claimToken)
                .put("status", status));
    result.path("finished").asBoolean();
  }

  private String executeIrreversibleAction(
      JsonNode action, Function<JsonNode, String> executeAction) {
    var request =
        new TransactionalSideEffectSupport.Request(
            action.path("intent_id").asText(), action.path("id").asText(),
            action.path("idempotency_key").asText(), action.path("name").asText(),
            action.path("arguments").deepCopy(),
                TransactionalSideEffectSupport.CapabilityTier.Neither);
    AtomicReference<Throwable> callbackFailure = new AtomicReference<>();
    try {
      return sideEffects
          .execute(
              request,
              (name, arguments, key) -> {
                try {
                  return CompletableFuture.completedFuture(
                      JSON.getNodeFactory().textNode(executeAction.apply(action.deepCopy())));
                } catch (Throwable error) {
                  callbackFailure.set(error);
                  return CompletableFuture.failedFuture(error);
                }
              },
              null)
          .toCompletableFuture()
          .join()
          .asText();
    } catch (CompletionException error) {
      Throwable original = callbackFailure.get();
      if (original instanceof RuntimeException runtimeException) throw runtimeException;
      if (original instanceof Error fatal) throw fatal;
      if (error.getCause() instanceof RuntimeException runtimeException) throw runtimeException;
      if (error.getCause() instanceof Error fatal) throw fatal;
      throw error;
    }
  }

  /**
   * Runs the shared resume lifecycle around host tool and continuation callbacks.
   */
  /**
   * Runs approval resume with default environment-drift verification settings.
   *
   * @param <T> type returned by the continuation callback
   * @param snapshotId snapshot identifier
   * @param expectedRevision expected snapshot revision
   * @param approved whether the action is approved
   * @param feedback optional reviewer feedback
   * @param executeAction callback that executes pending actions
   * @param continueRun callback that resumes the agent
   * @return the value returned by the continuation callback
   */
  public <T> T resume(
      String snapshotId,
      Long expectedRevision,
      boolean approved,
      String feedback,
      Function<JsonNode, String> executeAction,
      Function<ResumeContext, T> continueRun) {
    return resume(
        snapshotId,
        expectedRevision,
        approved,
        feedback,
        true,
        "warn",
        ".",
        executeAction,
        continueRun);
  }

  /**
   * Runs approval resume with explicit environment verification and drift policy.
   * @param <T> type returned by the continuation callback
   * @param snapshotId snapshot identifier
   * @param expectedRevision expected snapshot revision
   * @param approved whether the action is approved
   * @param feedback optional reviewer feedback
   * @param verifyEnvironment whether to verify for environment drift
   * @param onDrift environment drift policy
   * @param baseDir workspace root for drift verification
   * @param executeAction callback that executes pending actions
   * @param continueRun callback that resumes the agent
   * @return the value returned by the continuation callback
   */
  public <T> T resume(
      String snapshotId,
      Long expectedRevision,
      boolean approved,
      String feedback,
      boolean verifyEnvironment,
      String onDrift,
      String baseDir,
      Function<JsonNode, String> executeAction,
      Function<ResumeContext, T> continueRun) {
    Objects.requireNonNull(continueRun, "continueRun");
    JsonNode inspection =
        client.invoke(
            "approval.resume.inspect",
            JSON.createObjectNode()
                .put("handle", persistenceHandle)
                .put("snapshot_id", snapshotId)
                .put("verify_environment", verifyEnvironment)
                .put("on_drift", onDrift)
                .put("base_dir", baseDir));
    JsonNode drift = inspection.path("drift").deepCopy();
    if (inspection.path("blocked").asBoolean()) throw new ApprovalEnvironmentDriftException(drift);
    long revision =
        expectedRevision == null ? inspection.path("revision").asLong() : expectedRevision;
    Session session = begin(snapshotId, revision, approved, feedback);
    String warning =
        inspection.path("warning").isTextual() ? inspection.path("warning").asText() : null;
    ArrayNode history = null;
    try {
      ArrayNode actionResults = JSON.createArrayNode();
      if (session.plan.path("actions").isArray()) {
        for (JsonNode action : session.plan.path("actions")) {
          String name = action.path("name").asText();
          if (executeAction != null) {
            actionResults.addObject()
                .put("id", action.path("id").asText())
                .put("content", executeIrreversibleAction(action, executeAction));
          }
        }
      }
      ObjectNode historyRequest = JSON.createObjectNode();
      historyRequest.set(
          "history",
          session.plan.path("history").isArray()
              ? session.plan.path("history").deepCopy()
              : JSON.createArrayNode());
      if (warning != null) historyRequest.put("warning", warning);
      historyRequest.set("action_results", actionResults);
      historyRequest.set(
          "actions",
          session.plan.path("actions").isArray()
              ? session.plan.path("actions").deepCopy()
              : JSON.createArrayNode());
      history = (ArrayNode) client.invoke("approval.resume.history", historyRequest).path("history");
      saveProgress(session, history);
      T result =
          continueRun.apply(
              new ResumeContext(
                  session.snapshot(), session.plan(), history.deepCopy(), drift, warning));
      settle(session, "completed");
      return result;
    } catch (ApprovalRequiredException error) {
      ObjectNode request = settlementRequest(session, "approval_required");
      request.put("previous_snapshot_id", snapshotId);
      request.put("trace_id", session.plan().path("trace_id").asText("tr_default"));
      if (error.snapshotId() != null) request.put("next_snapshot_id", error.snapshotId());
      request.set("history", error.history() == null
          ? (history == null ? JSON.createArrayNode() : history.deepCopy())
          : error.history());
      request.set("action", error.action());
      request.set("source_data", error.sourceData());
      request.set("inherited_source_data", error.inheritedSourceData());
      client.invoke("approval.resume.settle", request);
      throw error;
    } catch (RuntimeException | Error error) {
      try { settle(session, "failed"); }
      catch (RuntimeException | Error ignored) { /* Preserve the callback or continuation failure. */ }
      throw error;
    }
  }

  private void settle(Session session, String outcome) {
    client.invoke("approval.resume.settle", settlementRequest(session, outcome));
  }

  private ObjectNode settlementRequest(Session session, String outcome) {
    return JSON.createObjectNode()
        .put("handle", persistenceHandle)
        .put("snapshot_id", session.plan.path("snapshot_id").asText())
        .put("claim_token", session.claimToken())
        .put("outcome", outcome);
  }

    /**
   * Immutable state passed to the continuation after approved actions are replayed.
   *
   * @param snapshot the saved snapshot
   * @param plan the resume plan
   * @param history the conversation history
   * @param environmentDrift the environment drift details
   * @param environmentWarning the environment drift warning
   */
  public record ResumeContext(
      JsonNode snapshot,
      JsonNode plan,
      ArrayNode history,
      JsonNode environmentDrift,
      String environmentWarning) {}

  /** Indicates that resume was blocked because the environment changed after approval. */
  public static final class ApprovalEnvironmentDriftException extends RuntimeException {
    private final JsonNode drift;

    /**
     * Creates the exception with a snapshot of the drift report.
     *
     * @param drift environment drift details to include in the exception
     */
    public ApprovalEnvironmentDriftException(JsonNode drift) {
      super("Environmental drift: " + drift.size() + " files modified.");
      this.drift = drift.deepCopy();
    }

    /**
     * Returns a defensive copy of the environment drift details.
     *
     * @return a defensive copy of the drift report
     */
    public JsonNode drift() {
      return drift.deepCopy();
    }
  }

  /** Mutable revision-bound claim state for an in-progress approval resume. */
  public static final class Session {
    private ObjectNode snapshot;
    private final ObjectNode plan;
    private long revision;
    private final String claimToken;

    private Session(JsonNode snapshot, JsonNode plan, long revision, String claimToken) {
      this.snapshot = snapshot.deepCopy();
      this.plan = plan.deepCopy();
      this.revision = revision;
      this.claimToken = claimToken;
    }

    /**
     * Returns a defensive copy of the persisted snapshot.
     *
     * @return a defensive copy of the saved snapshot
     */
    public JsonNode snapshot() {
      return snapshot.deepCopy();
    }

    /**
     * Returns a defensive copy of the resume plan.
     *
     * @return a defensive copy of the resume plan
     */
    public JsonNode plan() {
      return plan.deepCopy();
    }

    /**
     * Returns the current persisted revision.
     *
     * @return the current persisted revision
     */
    public long revision() {
      return revision;
    }

    /**
     * Returns the claim token required to mutate or finalize this session.
     *
     * @return the token required to change or finalize this session
     */
    public String claimToken() {
      return claimToken;
    }
  }
}
