package main

// facade_cases.go runs the facade-method conformance cases (PersistenceStore diagnostics, ApprovalResumeSession,
// DurableWorkflow methods): the operations the generated facades call, and the DurableWorkflow host-callback entry
// points with a host step probe.

import (
	"fmt"
	"sort"
	"strings"
)

func runFacadeMethodSection(client *IshClient, kind string) (map[string]any, error) {
	created, err := invoke(client, "persistence.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	store := c_handle(created)
	var result map[string]any
	switch kind {
	case "persistence_diagnostics":
		result, err = runPersistenceDiagnosticsCase(client, store)
	case "approval_resume_session":
		result, err = runApprovalResumeSessionCase(client, store)
	default:
		result, err = runDurableWorkflowMethodsCase(client, store)
	}
	if err != nil {
		return nil, err
	}
	if err := c_close(client, store); err != nil {
		return nil, err
	}
	return result, nil
}

func runPersistenceDiagnosticsCase(client *IshClient, store string) (map[string]any, error) {
	telemetry := func(extra map[string]any) (map[string]any, error) {
		request := map[string]any{"handle": store}
		for key, value := range extra {
			request[key] = value
		}
		return invoke(client, "persistence.telemetry", request)
	}
	if _, err := telemetry(map[string]any{"action": "configure", "diagnostic_capacity": 2}); err != nil {
		return nil, err
	}
	for index, operation := range []string{"write", "flush", "close"} {
		if _, err := telemetry(map[string]any{"action": "record_diagnostic", "operation": operation, "error_type": "IOError",
			"message": operation + " failed", "timestamp": float64(index + 1)}); err != nil {
			return nil, err
		}
	}
	diagnostics, err := telemetry(map[string]any{"action": "diagnostics"})
	if err != nil {
		return nil, err
	}
	rows := diagnostics["diagnostics"]
	if _, err := telemetry(map[string]any{"action": "clear_diagnostics"}); err != nil {
		return nil, err
	}
	afterClear, err := telemetry(map[string]any{"action": "diagnostics"})
	if err != nil {
		return nil, err
	}
	for _, elapsed := range []float64{10.0, 20.0, 30.0, 40.0} {
		if _, err := telemetry(map[string]any{"action": "record_latency", "elapsed_ms": elapsed}); err != nil {
			return nil, err
		}
	}
	percentiles, err := telemetry(map[string]any{"action": "latency_percentiles"})
	if err != nil {
		return nil, err
	}
	samples, err := invoke(client, "persistence.latency_samples", map[string]any{"handle": store})
	if err != nil {
		return nil, err
	}
	walMode, err := invoke(client, "persistence.info", map[string]any{"handle": store})
	if err != nil {
		return nil, err
	}
	return map[string]any{
		"diagnostic_operations":   c_pluck(rows, "operation"),
		"diagnostic_messages":     c_pluck(rows, "message"),
		"diagnostic_timestamps":   c_pluck(rows, "timestamp"),
		"diagnostics_after_clear": len(asSlice(afterClear["diagnostics"])),
		"latency_percentiles":     percentiles,
		"latency_samples":         samples["samples"],
		"wal_mode":                walMode["wal_mode"],
	}, nil
}

func runApprovalResumeSessionCase(client *IshClient, store string) (map[string]any, error) {
	if _, err := invoke(client, "persistence.snapshot.save", map[string]any{"handle": store, "snapshot_id": "snap_session", "payload": map[string]any{
		"snapshot_id": "snap_session", "trace_id": "tr_session", "status": "pending_approval", "step_index": 0,
		"history_json": "[]", "pending_actions_json": `[{"id":"call_1","name":"write","arguments":{}}]`}}); err != nil {
		return nil, err
	}
	begin := map[string]any{"persistence_handle": store, "snapshot_id": "snap_session", "approved": true}
	begun, err := invoke(client, "approval.resume.session.begin", begin)
	if err != nil {
		return nil, err
	}
	session := c_handle(begun)
	first, err := invoke(client, "approval.resume.session.state", map[string]any{"handle": session})
	if err != nil {
		return nil, err
	}
	_, secondErr := invoke(client, "approval.resume.session.begin", begin)
	history := c_field(first, "plan", "history")
	saved := []any{}
	for i := 0; i < 2; i++ {
		progress, err := invoke(client, "approval.resume.session.save_progress", map[string]any{"handle": session, "history": history})
		if err != nil {
			return nil, err
		}
		saved = append(saved, progress["revision"])
	}
	now, err := invoke(client, "approval.resume.session.state", map[string]any{"handle": session})
	if err != nil {
		return nil, err
	}
	finished, err := invoke(client, "approval.resume.session.finish", map[string]any{"handle": session, "status": "completed"})
	if err != nil {
		return nil, err
	}
	_, finishErr := invoke(client, "approval.resume.session.finish", map[string]any{"handle": session})
	claim, err := invoke(client, "persistence.snapshot.get_resume_claim", map[string]any{"handle": store, "snapshot_id": "snap_session"})
	if err != nil {
		return nil, err
	}
	if err := c_close(client, session); err != nil {
		return nil, err
	}
	_, closedErr := invoke(client, "approval.resume.session.state", map[string]any{"handle": session})
	return map[string]any{
		"first_revision":         first["revision"],
		"claim_token_present":    asString(first["claim_token"]) != "",
		"finished_initially":     first["finished"],
		"plan_status":            c_field(first, "plan", "status"),
		"plan_action_ids":        c_pluck(c_field(first, "plan", "actions"), "id"),
		"second_claim_refused":   secondErr != nil,
		"saved_revisions":        saved,
		"state_revision":         now["revision"],
		"claim_token_stable":     fmt.Sprint(now["claim_token"]) == fmt.Sprint(first["claim_token"]),
		"finished":               finished["finished"],
		"second_finish_refused":  finishErr != nil && strings.Contains(finishErr.Error(), "already finished"),
		"claim_status":           c_field(claim, "claim", "status"),
		"closed_session_refused": closedErr != nil && strings.Contains(closedErr.Error(), "Invalid approval session handle"),
	}, nil
}

func runDurableWorkflowMethodsCase(client *IshClient, store string) (map[string]any, error) {
	const wf = "wf-methods"
	stepKey, err := invoke(client, "workflow.step_key", map[string]any{"step_name": "charge", "position": 0, "input": map[string]any{"amount": 7}})
	if err != nil {
		return nil, err
	}
	retry, err := invoke(client, "workflow.retry_policy", map[string]any{"retries": 2, "backoff_seconds": 0.5, "backoff_factor": 2.0, "failed_attempt": 1})
	if err != nil {
		return nil, err
	}
	decision, err := invoke(client, "workflow.step_decision", map[string]any{"status": "completed", "input": map[string]any{"a": 1},
		"stored_input": map[string]any{"a": 1}, "stored_output": map[string]any{"ok": true}})
	if err != nil {
		return nil, err
	}
	runStep, err := invoke(client, "workflow.run_step", map[string]any{"handle": store, "workflow_id": wf, "operation": "crypto.sha256",
		"step_name": "hash", "input": map[string]any{"text": "hello"}})
	if err != nil {
		return nil, err
	}
	charge := map[string]any{"handle": store, "workflow_id": wf, "step_name": "charge", "step_key": "charge-1", "input": map[string]any{"amount": 7}}
	_, hostErr := c_facadeEntry(client, false, charge, &c_stepProbe{})
	reconcile, err := invoke(client, "workflow.reconcile_claim", map[string]any{"handle": store, "workflow_id": wf, "step_name": "charge",
		"step_key": "charge-1", "resolution": "completed", "output": map[string]any{"receipt": "r-1"}, "process_stopped": true, "safe_to_retry": false})
	if err != nil {
		return nil, err
	}
	listed, err := invoke(client, "persistence.workflow.steps", map[string]any{"handle": store, "workflow_id": wf})
	if err != nil {
		return nil, err
	}
	var claimStatus any
	for _, claim := range asSlice(listed["execution_claims"]) {
		if asMap(claim)["step_key"] == "charge-1" {
			claimStatus = asMap(claim)["status"]
			break
		}
	}
	replayProbe := &c_stepProbe{output: map[string]any{"x": 1}, answers: true}
	replay, err := c_facadeEntry(client, false, charge, replayProbe)
	if err != nil {
		return nil, err
	}
	steps, err := invoke(client, "persistence.workflow.steps", map[string]any{"handle": store, "workflow_id": wf})
	if err != nil {
		return nil, err
	}
	stepStatuses := []string{}
	for _, step := range asSlice(steps["steps"]) {
		stepStatuses = append(stepStatuses, asString(asMap(step)["step_name"])+":"+asString(asMap(step)["status"]))
	}
	sort.Strings(stepStatuses)
	graph := func(node, workflowID string) map[string]any {
		return map[string]any{"handle": store, "workflow_id": workflowID, "initial_state": map[string]any{}, "graph": map[string]any{
			"entry": node, "nodes": []any{map[string]any{"id": node, "kind": "step", "handler": node, "requires_approval": true}},
			"edges": map[string]any{node: []any{"END"}}, "parallel_edges": map[string]any{}, "conditional_edges": map[string]any{},
			"reducers": map[string]any{}}}
	}
	deploy := &c_stepProbe{output: map[string]any{"deployed": true}, answers: true}
	paused, err := c_facadeEntry(client, true, graph("deploy", "wf-approve"), deploy)
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "workflow.approve", map[string]any{"handle": store, "snapshot_id": paused["snapshot_id"]}); err != nil {
		return nil, err
	}
	approved, err := c_facadeEntry(client, true, graph("deploy", "wf-approve"), deploy)
	if err != nil {
		return nil, err
	}
	publish := &c_stepProbe{output: map[string]any{"published": true}, answers: true}
	pending, err := c_facadeEntry(client, true, graph("publish", "wf-reject"), publish)
	if err != nil {
		return nil, err
	}
	if _, err := invoke(client, "workflow.reject", map[string]any{"handle": store, "snapshot_id": pending["snapshot_id"], "feedback": "not now"}); err != nil {
		return nil, err
	}
	rejected, err := c_facadeEntry(client, true, graph("publish", "wf-reject"), publish)
	if err != nil {
		return nil, err
	}
	gate, err := c_facadeEntry(client, true, graph("gate", "wf-raise"), &c_stepProbe{output: map[string]any{}, answers: true})
	if err != nil {
		return nil, err
	}
	_, approvalIsObject := gate["approval"].(map[string]any)
	return map[string]any{
		"workflow_id":              wf,
		"step_key":                 stepKey["step_key"],
		"retry_policy":             retry,
		"decision":                 decision["decision"],
		"decision_output":          decision["output"],
		"run_step_status":          runStep["status"],
		"run_step_output":          runStep["output"],
		"host_step_failed":         hostErr != nil,
		"reconcile_resolved":       reconcile["resolved"],
		"reconcile_resolution":     reconcile["resolution"],
		"claim_status":             claimStatus,
		"replay_output":            replay["output"],
		"replay_callback_calls":    replayProbe.count(),
		"step_statuses":            stepStatuses,
		"pending_status":           paused["status"],
		"pending_node":             paused["node_id"],
		"approved_status":          approved["status"],
		"approved_state":           approved["state"],
		"approved_callback_calls":  deploy.count(),
		"rejected_rerun_status":    rejected["status"],
		"raised_approval_required": gate["status"] == "pending_approval" && approvalIsObject,
	}, nil
}
