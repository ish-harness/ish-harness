package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.JsonNodeFactory;
import com.fasterxml.jackson.databind.node.ObjectNode;

/** Builds the ApprovalRequiredException a host raises: the generated (message, details) constructor with the details Rust reads. */
final class TestApprovals {
  private TestApprovals() {}

  static ApprovalRequiredException approval(String reason, JsonNode action, String snapshotId, JsonNode sourceData) {
    ObjectNode details = JsonNodeFactory.instance.objectNode().put("reason", reason);
    if (snapshotId != null) details.put("snapshot_id", snapshotId);
    if (action != null) details.set("action", action);
    if (sourceData != null) details.set("source_data", sourceData);
    return new ApprovalRequiredException(reason, details);
  }
}
