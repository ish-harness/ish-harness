package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;

/** Storage callbacks for durable host steps. Rust owns all workflow transitions. */
public interface WorkflowPersistenceAdapter {
  JsonNode getStepResult(JsonNode request);
  boolean claimWorkflowStep(JsonNode request);
  void saveStepResult(JsonNode request);
}
