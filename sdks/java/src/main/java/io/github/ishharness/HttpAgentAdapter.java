package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.Objects;
import java.util.function.BooleanSupplier;
import java.util.function.Consumer;
import java.util.function.Function;

/** Host callbacks consumed by the Rust-routed agent HTTP server adapter. */
public final class HttpAgentAdapter {
  @FunctionalInterface
  public interface StreamCallback {
    Iterable<JsonNode> stream(String prompt, BooleanSupplier cancelled);
  }

  @FunctionalInterface
  public interface EventCallback {
    Iterable<JsonNode> events(String topic, BooleanSupplier cancelled);
  }

  @FunctionalInterface
  public interface ResumeCallback {
    JsonNode resume(String snapshotId, boolean approved, JsonNode feedback) throws Exception;
  }

  public final String name;
  public final Function<String, JsonNode> run;
  public final StreamCallback stream;
  public final EventCallback events;
  public final Function<String, JsonNode> lookupApproval;
  public final ResumeCallback resume;
  public final Consumer<ApprovalRequiredException> onApprovalRequired;

  public HttpAgentAdapter(
      String name,
      Function<String, JsonNode> run,
      StreamCallback stream,
      EventCallback events,
      Function<String, JsonNode> lookupApproval,
      ResumeCallback resume,
      Consumer<ApprovalRequiredException> onApprovalRequired) {
    this.name = Objects.requireNonNull(name, "name");
    this.run = Objects.requireNonNull(run, "run");
    this.stream = stream;
    this.events = events;
    this.lookupApproval = lookupApproval;
    this.resume = resume;
    this.onApprovalRequired = onApprovalRequired;
  }

  public HttpAgentAdapter(String name, Function<String, JsonNode> run) {
    this(name, run, null, null, null, null, null);
  }
}
