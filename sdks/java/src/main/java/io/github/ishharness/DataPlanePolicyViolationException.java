package io.github.ishharness;

/** A host policy callback denied a data-plane operation. */
public final class DataPlanePolicyViolationException extends SecurityException {
  private final String agentName;
  private final String sourceTool;

  public DataPlanePolicyViolationException(String message, String agentName, String sourceTool) {
    super(message);
    this.agentName = agentName;
    this.sourceTool = sourceTool;
  }

  public String agentName() {
    return agentName;
  }

  public String sourceTool() {
    return sourceTool;
  }
}
