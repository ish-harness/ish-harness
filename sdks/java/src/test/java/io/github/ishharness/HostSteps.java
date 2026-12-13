package io.github.ishharness;

import java.util.concurrent.CompletionStage;

/** Test helper: one durable host step through the DurableWorkflow facade over the request's own persistence handle. */
final class HostSteps {
  private HostSteps() {}

  static CompletionStage<WorkflowCallbackStepRunResponse> run(IshClient ish, WorkflowCallbackStepRunRequest request, IshClient.HostStepExecutor execute,
      IshClient.CancellationToken cancellation) {
    return DurableWorkflow.fromHandle(ish, request.handle(), request.workflowId()).runHostStepAsync(request, execute, cancellation);
  }
}
