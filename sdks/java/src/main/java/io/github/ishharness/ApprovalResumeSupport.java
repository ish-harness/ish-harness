package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.Objects;

/** Rust-backed approval planning, revision-bound claims, progress saves, and finalization. */
public final class ApprovalResumeSupport {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String persistenceHandle;

  /**
   * Creates approval-resume support bound to a persistence handle.
   *
   * @param client shared runtime client
   * @param persistenceHandle persistence handle
   */
  public ApprovalResumeSupport(IshClient client, String persistenceHandle) {
    this.client = Objects.requireNonNull(client, "client");
    this.persistenceHandle = persistenceHandle;
  }

  /** Lists persisted approval progress for a saved snapshot. */
  public JsonNode history(JsonNode history, JsonNode actionResults, JsonNode warning, JsonNode actions) {
    ObjectNode request = JSON.createObjectNode();
    request.set("history", Objects.requireNonNull(history, "history"));
    request.set("action_results", Objects.requireNonNull(actionResults, "actionResults"));
    if (warning != null) request.set("warning", warning);
    if (actions != null) request.set("actions", actions);
    return client.invoke("approval.resume.history", request);
  }

  /** Inspects a saved approval snapshot and its current revision. */
  public JsonNode inspect(String snapshotId, Boolean verifyEnvironment, String onDrift, String baseDir) {
    ObjectNode request = JSON.createObjectNode()
        .put("handle", persistenceHandle)
        .put("snapshot_id", Objects.requireNonNull(snapshotId, "snapshotId"));
    if (verifyEnvironment != null) request.put("verify_environment", verifyEnvironment);
    if (onDrift != null) request.put("on_drift", onDrift);
    if (baseDir != null) request.put("base_dir", baseDir);
    return client.invoke("approval.resume.inspect", request);
  }

  /** Settles a revision-bound resume claim. */
  public JsonNode settle(String snapshotId, String claimToken, String outcome, JsonNode details) {
    ObjectNode request = JSON.createObjectNode()
        .put("handle", persistenceHandle)
        .put("snapshot_id", Objects.requireNonNull(snapshotId, "snapshotId"))
        .put("claim_token", Objects.requireNonNull(claimToken, "claimToken"))
        .put("outcome", Objects.requireNonNull(outcome, "outcome"));
    if (details != null && details.isObject()) details.fields().forEachRemaining(entry -> request.set(entry.getKey(), entry.getValue().deepCopy()));
    return client.invoke("approval.resume.settle", request);
  }

  /**
   * Claims a saved approval snapshot using its current revision and approves it.
   *
   * @param snapshotId snapshot identifier
   * @return the claimed approval session
   */
  public Session begin(String snapshotId) {
    return begin(snapshotId, null, null, null);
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
      String snapshotId, Long expectedRevision, Boolean approved, String feedback) {
    ObjectNode request =
        JSON.createObjectNode()
            .put("handle", persistenceHandle)
            .put("snapshot_id", snapshotId);
    if (approved != null) request.put("approved", approved);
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
  public JsonNode saveProgress(Session session, ArrayNode history) {
    Objects.requireNonNull(session, "session");
    Objects.requireNonNull(history, "history");
    ObjectNode request =
        JSON.createObjectNode()
            .put("handle", persistenceHandle)
            .put("snapshot_id", session.plan.path("snapshot_id").asText())
            .put("expected_revision", session.revision)
            .put("claim_token", session.claimToken);
    JsonNode approved = session.plan.get("approved");
    if (approved != null && !approved.isNull()) request.set("approved", approved.deepCopy());
    request.set("history", history.deepCopy());
    JsonNode result = client.invoke("approval.resume.save_progress", request);
    if (result.has("revision")) session.revision = result.path("revision").asLong();
    if (result.path("snapshot").isObject()) session.snapshot = (ObjectNode) result.path("snapshot").deepCopy();
    return result;
  }

  /**
   * Finalizes a successfully resumed approval session.
   *
   * @param session active resume session
   */
  public JsonNode finish(Session session) {
    return finish(session, null);
  }

  /**
   * Finalizes a session with either completed or uncertain status.
   *
   * @param session active resume session
   * @param status final status
   */
  public JsonNode finish(Session session, String status) {
    Objects.requireNonNull(session, "session");
    ObjectNode request = JSON.createObjectNode()
        .put("handle", persistenceHandle)
        .put("snapshot_id", session.plan.path("snapshot_id").asText())
        .put("claim_token", session.claimToken);
    if (status != null) request.put("status", status);
    return client.invoke("approval.resume.finish", request);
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
