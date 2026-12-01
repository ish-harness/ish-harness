package io.github.ishharness;

/** Thrown when a durable host callback step must wait for approval. */
public final class WorkflowStepApprovalRequiredException extends RuntimeException {
  private final String stepName;
  private final String snapshotId;

  public WorkflowStepApprovalRequiredException(String stepName, String snapshotId) {
    super("Workflow step '" + stepName + "' requires approval (snapshot " + snapshotId + ")");
    this.stepName = stepName;
    this.snapshotId = snapshotId;
  }

  public String stepName() {
    return stepName;
  }

  public String snapshotId() {
    return snapshotId;
  }
}
