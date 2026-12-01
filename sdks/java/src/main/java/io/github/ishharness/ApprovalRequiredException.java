package io.github.ishharness;

import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;

/** Continuation signal describing a new human approval pause. */
public final class ApprovalRequiredException extends RuntimeException {
  private final String reason;
  private final String snapshotId;
  private final ObjectNode action;
  private final ArrayNode history;
  private final ObjectNode sourceData;
  private final ObjectNode inheritedSourceData;

  /**
   * Signals that a tool action must pause for approval, retaining resume state.
   * @param reason approval reason
   * @param action pending action
   * @param snapshotId snapshot identifier
   * @param history resume history
   * @param sourceData action source data
   * @param inheritedSourceData inherited source data
   */
  public ApprovalRequiredException(
      String reason,
      ObjectNode action,
      String snapshotId,
      ArrayNode history,
      ObjectNode sourceData,
      ObjectNode inheritedSourceData) {
    super("Approval required: " + reason);
    if (action == null) throw new IllegalArgumentException("action is required");
    this.reason = reason;
    this.snapshotId = snapshotId;
    this.action = action.deepCopy();
    this.history = history == null ? null : history.deepCopy();
    this.sourceData =
        sourceData == null
            ? com.fasterxml.jackson.databind.node.JsonNodeFactory.instance.objectNode()
            : sourceData.deepCopy();
    this.inheritedSourceData =
        inheritedSourceData == null
            ? com.fasterxml.jackson.databind.node.JsonNodeFactory.instance.objectNode()
            : inheritedSourceData.deepCopy();
  }

  /**
   * Creates an approval pause with only its reason and pending action.
   *
   * @param reason approval reason
   * @param action pending action
   */
  public ApprovalRequiredException(String reason, ObjectNode action) {
    this(reason, action, null, null, null, null);
  }

  /**
   * Returns the explanation for the approval pause.
   *
   * @return the approval reason
   */
  public String reason() {
    return reason;
  }

  /**
   * Returns the snapshot identifier, or {@code null} when none was supplied.
   *
   * @return the snapshot identifier, or null if absent
   */
  public String snapshotId() {
    return snapshotId;
  }

  /**
   * Returns a defensive copy of the pending action.
   *
   * @return a defensive copy of the pending action
   */
  public ObjectNode action() {
    return action.deepCopy();
  }

  /**
   * Returns a copy of resume history, or {@code null} when it was not supplied.
   *
   * @return a defensive copy of resume history, or null when absent
   */
  public ArrayNode history() {
    return history == null ? null : history.deepCopy();
  }

  /**
   * Returns a defensive copy of the action's source data.
   *
   * @return a defensive copy of action source data
   */
  public ObjectNode sourceData() {
    return sourceData.deepCopy();
  }

  /**
   * Returns a defensive copy of source data inherited from prior state.
   *
   * @return a defensive copy of inherited source data
   */
  public ObjectNode inheritedSourceData() {
    return inheritedSourceData.deepCopy();
  }
}
