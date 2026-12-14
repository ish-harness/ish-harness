package main

// facade_cases.go runs the facade-method conformance cases (PersistenceStore diagnostics, ApprovalResumeSession,
// DurableWorkflow methods) through the generated facades.

import (
	"context"
	"errors"
	"fmt"
	"sort"
	"strings"

	gen "github.com/ish-harness/ish-harness/sdks/go/ish"
)

func runFacadeMethodSection(client *IshClient, kind string) (_ map[string]any, closeErr error) {
	store, err := gen.CreatePersistenceStore(client.c, gen.PersistenceCreateRequest{})
	if err != nil {
		return nil, err
	}
	defer closeInto(&closeErr, store)
	switch kind {
	case "persistence_diagnostics":
		return runPersistenceDiagnosticsCase(store)
	case "approval_resume_session":
		return runApprovalResumeSessionCase(client, store)
	default:
		return runDurableWorkflowMethodsCase(store)
	}
}

func runPersistenceDiagnosticsCase(store *gen.PersistenceStore) (map[string]any, error) {
	if err := store.SetDiagnosticCapacity(gen.PersistenceTelemetryRequest{DiagnosticCapacity: ref(int64(2))}); err != nil {
		return nil, err
	}
	for i, op := range []string{"write", "flush", "close"} {
		if err := store.RecordDiagnostic(gen.PersistenceTelemetryRequest{Operation: ref(op), ErrorType: ref("IOError"),
			Message: ref(op + " failed"), Timestamp: ref(float64(i + 1))}); err != nil {
			return nil, err
		}
	}
	rows, err := telemetryDiagnostics(store)
	if err != nil {
		return nil, err
	}
	if err := store.ClearDiagnostics(gen.PersistenceTelemetryRequest{}); err != nil {
		return nil, err
	}
	after, err := telemetryDiagnostics(store)
	if err != nil {
		return nil, err
	}
	for _, ms := range []float64{10, 20, 30, 40} {
		if err := store.RecordCommitLatency(gen.PersistenceTelemetryRequest{ElapsedMs: ref(ms)}); err != nil {
			return nil, err
		}
	}
	percentiles, err := telemetryLatency(store)
	if err != nil {
		return nil, err
	}
	samples, err := store.CommitLatencySamples(gen.PersistenceLatencySamplesRequest{})
	if err != nil {
		return nil, err
	}
	wal, err := store.WalMode(gen.PersistenceInfoRequest{})
	if err != nil {
		return nil, err
	}
	ops, msgs, stamps := []any{}, []any{}, []any{}
	for _, row := range rows {
		m := asMap(row)
		ops, msgs, stamps = append(ops, m["operation"]), append(msgs, m["message"]), append(stamps, m["timestamp"])
	}
	return map[string]any{
		"diagnostic_operations": ops, "diagnostic_messages": msgs, "diagnostic_timestamps": stamps,
		"diagnostics_after_clear": len(after), "latency_percentiles": percentiles, "latency_samples": samples,
		"wal_mode": string(wal),
	}, nil
}

func runApprovalResumeSessionCase(client *IshClient, store *gen.PersistenceStore) (map[string]any, error) {
	if err := store.SaveSnapshot(gen.PersistenceSnapshotSaveRequest{SnapshotId: ref("snap_session"), Payload: map[string]any{
		"snapshot_id": "snap_session", "trace_id": "tr_session", "status": "pending_approval", "step_index": 0,
		"history_json": "[]", "pending_actions_json": `[{"id":"call_1","name":"write","arguments":{}}]`}}); err != nil {
		return nil, err
	}
	begin := gen.ApprovalResumeSessionBeginRequest{SnapshotId: ref("snap_session")}
	session, err := gen.CreateApprovalResumeSession(client.c, begin, store)
	if err != nil {
		return nil, err
	}
	first, err := session.State(gen.ApprovalResumeSessionStateRequest{})
	if err != nil {
		return nil, err
	}
	_, secondErr := gen.CreateApprovalResumeSession(client.c, begin, store)
	history := []map[string]any{}
	for _, item := range asSlice(first.Plan["history"]) {
		history = append(history, asMap(item))
	}
	saved := []any{}
	for i := 0; i < 2; i++ {
		res, err := session.SaveProgress(gen.ApprovalResumeSessionSaveProgressRequest{History: history})
		if err != nil {
			return nil, err
		}
		saved = append(saved, res.Revision)
	}
	now, err := session.State(gen.ApprovalResumeSessionStateRequest{})
	if err != nil {
		return nil, err
	}
	finished, err := session.Finish(gen.ApprovalResumeSessionFinishRequest{Status: ref(gen.ApprovalResumeSessionFinishRequestStatusCompleted)})
	if err != nil {
		return nil, err
	}
	_, finishErr := session.Finish(gen.ApprovalResumeSessionFinishRequest{})
	claim, err := store.GetResumeClaim(gen.PersistenceSnapshotGetResumeClaimRequest{SnapshotId: ref("snap_session")})
	if err != nil {
		return nil, err
	}
	if err := session.Close(); err != nil {
		return nil, err
	}
	_, closedErr := session.State(gen.ApprovalResumeSessionStateRequest{})
	actionIDs := []any{}
	for _, action := range asSlice(first.Plan["actions"]) {
		actionIDs = append(actionIDs, asMap(action)["id"])
	}
	claimStatus := any(nil)
	if claim != nil {
		claimStatus = claim.Status
	}
	return map[string]any{
		"first_revision": first.Revision, "claim_token_present": first.ClaimToken != "", "finished_initially": first.Finished,
		"plan_status": first.Plan["status"], "plan_action_ids": actionIDs, "second_claim_refused": secondErr != nil,
		"saved_revisions": saved, "state_revision": now.Revision, "claim_token_stable": now.ClaimToken == first.ClaimToken,
		"finished":               finished,
		"second_finish_refused":  finishErr != nil && strings.Contains(finishErr.Error(), "already finished"),
		"claim_status":           claimStatus,
		"closed_session_refused": closedErr != nil && strings.Contains(closedErr.Error(), "Invalid approval session handle"),
	}, nil
}

func approvalGraph(store *gen.PersistenceStore, workflowID, node string, output map[string]any, calls *int) (*gen.DurableWorkflow, error) {
	wf, err := gen.CreateDurableWorkflow(nil, workflowID, gen.PersistenceCreateRequest{}, store)
	if err != nil {
		return nil, err
	}
	step := func(context.Context, any) (any, error) { *calls++; return output, nil }
	approval := true
	return wf.AddStep(node, gen.ExecutorFunc(step), &gen.WorkflowStepOptions{RequiresApproval: &approval}).Entry(node).AddEdge(node, "END"), nil
}

func runDurableWorkflowMethodsCase(store *gen.PersistenceStore) (map[string]any, error) {
	ctx := context.Background()
	wf, err := gen.CreateDurableWorkflow(nil, "wf-methods", gen.PersistenceCreateRequest{}, store)
	if err != nil {
		return nil, err
	}
	out := map[string]any{"workflow_id": wf.WorkflowId()}
	stepKey, err := wf.StepKey(gen.WorkflowStepKeyRequest{StepName: ref("charge"), Position: ref(int64(0)), Input: map[string]any{"amount": 7}})
	if err != nil {
		return nil, err
	}
	retry, err := wf.RetryPolicy(gen.WorkflowRetryPolicyRequest{Retries: ref(int64(2)), BackoffSeconds: ref(0.5), BackoffFactor: ref(2.0), FailedAttempt: ref(int64(1))})
	if err != nil {
		return nil, err
	}
	decision, err := wf.DecideStep(gen.WorkflowStepDecisionRequest{Status: ref("completed"), Input: map[string]any{"a": 1},
		StoredInput: map[string]any{"a": 1}, StoredOutput: map[string]any{"ok": true}})
	if err != nil {
		return nil, err
	}
	runStep, err := wf.RunStep(gen.WorkflowRunStepRequest{Operation: ref("crypto.sha256"), StepName: ref("hash"), Input: map[string]any{"text": "hello"}})
	if err != nil {
		return nil, err
	}
	charge := gen.WorkflowCallbackStepRunRequest{StepName: ref("charge"), StepKey: ref("charge-1"), Input: map[string]any{"amount": 7}}
	_, hostErr := wf.RunHostStep(ctx, charge, gen.ExecutorFunc(func(context.Context, any) (any, error) { return nil, errors.New("boom") }))
	reconcile, err := wf.ReconcileClaim(gen.WorkflowReconcileClaimRequest{StepName: ref("charge"), StepKey: ref("charge-1"),
		Resolution: ref(gen.WorkflowReconcileClaimRequestResolutionCompleted), Output: map[string]any{"receipt": "r-1"},
		ProcessStopped: ref(true), SafeToRetry: ref(false)})
	if err != nil {
		return nil, err
	}
	claims, err := wf.ExecutionClaims(gen.PersistenceWorkflowStepsRequest{})
	if err != nil {
		return nil, err
	}
	claimStatus := any(nil)
	for _, claim := range claims {
		if claim.StepKey == "charge-1" {
			claimStatus = claim.Status
		}
	}
	replayCalls := 0
	replay, err := wf.RunHostStep(ctx, charge, gen.ExecutorFunc(func(context.Context, any) (any, error) { replayCalls++; return map[string]any{"x": 1}, nil }))
	if err != nil {
		return nil, err
	}
	steps, err := wf.Steps(gen.PersistenceWorkflowStepsRequest{})
	if err != nil {
		return nil, err
	}
	statuses := []string{}
	for _, s := range steps {
		statuses = append(statuses, fmt.Sprintf("%s:%s", s.StepName, s.Status))
	}
	sort.Strings(statuses)
	deployCalls := 0
	deploy, err := approvalGraph(store, "wf-approve", "deploy", map[string]any{"deployed": true}, &deployCalls)
	if err != nil {
		return nil, err
	}
	paused, err := deploy.Run(ctx, map[string]any{})
	if err != nil {
		return nil, err
	}
	if err := deploy.Approve(gen.WorkflowApproveRequest{SnapshotId: *paused.SnapshotId}); err != nil {
		return nil, err
	}
	approved, err := deploy.Run(ctx, map[string]any{})
	if err != nil {
		return nil, err
	}
	publishCalls := 0
	publish, err := approvalGraph(store, "wf-reject", "publish", map[string]any{"published": true}, &publishCalls)
	if err != nil {
		return nil, err
	}
	pending, err := publish.Run(ctx, map[string]any{})
	if err != nil {
		return nil, err
	}
	if err := publish.Reject(gen.WorkflowRejectRequest{SnapshotId: *pending.SnapshotId, Feedback: ref("not now")}); err != nil {
		return nil, err
	}
	rejected, err := publish.Run(ctx, map[string]any{})
	if err != nil {
		return nil, err
	}
	gateCalls := 0
	gate, err := approvalGraph(store, "wf-raise", "gate", map[string]any{}, &gateCalls)
	if err != nil {
		return nil, err
	}
	_, raiseErr := gate.RaiseOnPendingApproval(true).Run(ctx, map[string]any{})
	var approvalErr *gen.ApprovalRequiredError
	out["step_key"] = stepKey
	out["retry_policy"] = map[string]any{"max_attempts": retry.MaxAttempts, "delay_after_failure": retry.DelayAfterFailure}
	out["decision"] = string(decision.Decision)
	out["decision_output"] = decision.Output
	out["run_step_status"] = runStep.Status
	out["run_step_output"] = runStep.Output
	out["host_step_failed"] = hostErr != nil
	out["reconcile_resolved"] = reconcile.Resolved
	out["reconcile_resolution"] = string(reconcile.Resolution)
	out["claim_status"] = claimStatus
	out["replay_output"] = replay.Output
	out["replay_callback_calls"] = replayCalls
	out["step_statuses"] = statuses
	out["pending_status"] = string(paused.Status)
	out["pending_node"] = paused.NodeId
	out["approved_status"] = string(approved.Status)
	out["approved_state"] = approved.State
	out["approved_callback_calls"] = deployCalls
	out["rejected_rerun_status"] = string(rejected.Status)
	out["raised_approval_required"] = errors.As(raiseErr, &approvalErr)
	return out, nil
}
