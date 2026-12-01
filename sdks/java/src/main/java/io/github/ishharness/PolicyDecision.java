package io.github.ishharness;

import com.fasterxml.jackson.annotation.JsonProperty;

/**
 * Typed data-plane callback result shared with the Rust policy contract.
 * @param allowed whether the payload may proceed
 * @param reason explanation for a rejection, when supplied
 * @param sanitizedPayload replacement JSON payload when sanitization changed the input
 */
public record PolicyDecision(
    boolean allowed, String reason, @JsonProperty("sanitized_payload") String sanitizedPayload) {
  public PolicyDecision(boolean allowed) {
    this(allowed, null, null);
  }

  public PolicyDecision(boolean allowed, String reason) {
    this(allowed, reason, null);
  }
}
