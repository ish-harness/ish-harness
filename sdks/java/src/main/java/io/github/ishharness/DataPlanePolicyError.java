package io.github.ishharness;

/** Invalid or failed host callback used by a data-plane policy. */
public class DataPlanePolicyError extends RuntimeException {
  public DataPlanePolicyError(String message) {
    super(message);
  }

  public DataPlanePolicyError(String message, Throwable cause) {
    super(message, cause);
  }
}
