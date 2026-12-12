package tests

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"path/filepath"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// Ports of the agent-run host-callback, async-job, durable-workflow, approval-resume, runner-checkpoint and
// transactional-side-effect assertions in sdks/go/{ish,ops_coverage_async,ops_coverage_persistence,
// ops_mutation_persistence,transactional_side_effect}_test.go. See sdks/generator/TEST_PORT_LEDGER.md.

func ptObject(t *testing.T, raw json.RawMessage) map[string]any {
	t.Helper()
	var out map[string]any
	if err := json.Unmarshal(raw, &out); err != nil || out == nil {
		t.Fatalf("not a JSON object: %s (%v)", raw, err)
	}
	return out
}

// ptRequest is an agent.run request map as the typed request.
func ptRequest(t *testing.T, request map[string]any) ish.AgentRunRequest {
	t.Helper()
	raw, err := json.Marshal(request)
	var out ish.AgentRunRequest
	if err != nil || json.Unmarshal(raw, &out) != nil {
		t.Fatalf("not an agent.run request: %s (%v)", raw, err)
	}
	return out
}

// ptModel adapts a test model (request map in, reply map out) to ish.ModelFunc.
func ptModel(fn func(map[string]any) (map[string]any, error)) ish.ModelFunc {
	return func(_ context.Context, req map[string]any) (map[string]any, error) { return fn(req) }
}

// TestEvalProtocolsHttpServerMetricsAndHostModelAgent (host model agent part).
func TestPortAgentRunWithHostModelToolAndLifecycleCallbacks(t *testing.T) {
	c := open(t)
	calls, lifecycle := 0, 0
	raw, err := c.RunRaw(context.Background(), ish.AgentRequest{
		Request: ptRequest(t, map[string]any{"agent_name": "go-host-model", "system_prompt": "Use tools.", "user_prompt": "Compute 21*2"}),
		Tools: []ish.AgentTool{{
			Descriptor: ish.AgentRunRequestToolsItem{Name: "double", Description: ptr("Double a number"),
				Parameters: map[string]any{"type": "object", "properties": map[string]any{"n": map[string]any{"type": "integer"}}}},
			Execute: func(_ context.Context, args map[string]any) (any, error) { return int64(num(t, args["n"])) * 2, nil },
		}},
		Lifecycle: func(context.Context, map[string]any) (any, bool, error) { lifecycle++; return nil, false, nil },
		Model: ptModel(func(map[string]any) (map[string]any, error) {
			calls++
			if calls == 1 {
				return map[string]any{
					"content":       nil,
					"tool_calls":    []any{map[string]any{"id": "c1", "name": "double", "arguments": map[string]any{"n": 21}}},
					"prompt_tokens": 1, "completion_tokens": 1,
				}, nil
			}
			return map[string]any{"content": "42", "tool_calls": []any{}, "prompt_tokens": 1, "completion_tokens": 1}, nil
		}),
	})
	if err != nil {
		t.Fatalf("agent run with host model callback failed: %v", err)
	}
	res := ptObject(t, raw)
	if res["content"] != "42" || num(t, res["tool_calls_count"]) != 1 {
		t.Fatalf("agent run with host model callback failed: res=%+v", res)
	}
	// Stronger than the old test: the callbacks were actually driven by Rust.
	if calls != 2 || lifecycle == 0 {
		t.Fatalf("model calls=%d lifecycle calls=%d", calls, lifecycle)
	}
}

// Streaming with host callbacks: the same run through the stream delivers events to the host.
func TestPortAgentStreamDeliversEventsToHost(t *testing.T) {
	c := open(t)
	events := 0
	raw, err := c.StreamRaw(context.Background(), ish.AgentRequest{
		Request: ptRequest(t, map[string]any{"agent_name": "go-stream", "user_prompt": "hi"}),
		Model: ptModel(func(map[string]any) (map[string]any, error) {
			return map[string]any{"content": "done", "tool_calls": []any{}, "prompt_tokens": 1, "completion_tokens": 1}, nil
		}),
	}, func(map[string]any) error { events++; return nil })
	if err != nil {
		t.Fatal(err)
	}
	if res := ptObject(t, raw); res["content"] != "done" || events == 0 {
		t.Fatalf("stream result=%+v events=%d", res, events)
	}
}

// A host policy decision is applied by Rust: with sanitize_literal_arguments the host is asked to sanitize the
// tool arguments and the tool receives what the host returned (same scenario as the conformance case
// literal_argument_sanitization_is_shared; sdks/go had no unit test for it).
func TestPortAgentRunHostPolicyDecisionIsAppliedByRust(t *testing.T) {
	c := open(t)
	asked, calls := 0, 0
	var seen []string
	raw, err := c.RunRaw(context.Background(), ish.AgentRequest{
		Request: ptRequest(t, map[string]any{"agent_name": "go-policy", "user_prompt": "do it", "sanitize_literal_arguments": true}),
		Tools: []ish.AgentTool{{
			Descriptor: ish.AgentRunRequestToolsItem{Name: "echo", Description: ptr("d"),
				Parameters: map[string]any{"type": "object", "properties": map[string]any{"text": map[string]any{"type": "string"}}}},
			Execute: func(_ context.Context, args map[string]any) (any, error) {
				text, _ := args["text"].(string)
				seen = append(seen, text)
				return "ok", nil
			},
		}},
		PolicyDecision: func(req map[string]any) (any, error) {
			asked++
			if req["action"] == "sanitize" {
				payload, _ := req["payload"].(string)
				return map[string]any{"allowed": true, "sanitized_payload": strings.ReplaceAll(payload, "password=hunter2", "password=[REDACTED_PASSWORD]")}, nil
			}
			return map[string]any{"allowed": true}, nil
		},
		Model: ptModel(func(map[string]any) (map[string]any, error) {
			calls++
			if calls == 1 {
				return map[string]any{
					"tool_calls":    []any{map[string]any{"id": "p1", "name": "echo", "arguments": map[string]any{"text": "password=hunter2"}}},
					"prompt_tokens": 1, "completion_tokens": 1,
				}, nil
			}
			return map[string]any{"content": "ok", "tool_calls": []any{}, "prompt_tokens": 1, "completion_tokens": 1}, nil
		}),
	})
	if err != nil {
		t.Fatal(err)
	}
	if asked == 0 {
		t.Fatalf("Rust never asked the host policy: raw=%s", raw)
	}
	if len(seen) != 1 || seen[0] != "password=[REDACTED_PASSWORD]" {
		t.Fatalf("tool did not receive the host-sanitized arguments: %q", seen)
	}
}

// TestAgentContainsModelAndToolCallbackPanics. The kernel words the failure "<request> callback panicked: <value>".
func TestPortAgentContainsModelAndToolCallbackPanics(t *testing.T) {
	c := open(t)
	_, err := c.RunRaw(context.Background(), ish.AgentRequest{
		Request: ptRequest(t, map[string]any{"agent_name": "go-model-panic", "user_prompt": "trigger model"}),
		Model:   ptModel(func(map[string]any) (map[string]any, error) { panic("model callback boom") }),
	})
	if err == nil || !strings.Contains(err.Error(), "callback panicked: model callback boom") {
		t.Fatalf("model callback panic did not become an SDK error: %v", err)
	}

	var seen []string
	_, err = c.RunRaw(context.Background(), ish.AgentRequest{
		Request: ptRequest(t, map[string]any{"agent_name": "go-tool-panic", "user_prompt": "trigger tool"}),
		Tools: []ish.AgentTool{{
			Descriptor: ish.AgentRunRequestToolsItem{Name: "explode", Description: ptr("panic in host callback"),
				Parameters: map[string]any{"type": "object", "properties": map[string]any{}}},
			Execute: func(context.Context, map[string]any) (any, error) { panic("tool callback boom") },
		}},
		Model: ptModel(func(req map[string]any) (map[string]any, error) {
			messages, _ := req["messages"].([]any)
			for _, m := range messages {
				if msg, _ := m.(map[string]any); msg["role"] == "tool" {
					seen = append(seen, fmt.Sprint(msg["content"]))
				}
			}
			if len(seen) > 0 {
				return map[string]any{"content": "done"}, nil
			}
			return map[string]any{
				"tool_calls":    []any{map[string]any{"id": "panic-1", "name": "explode", "arguments": map[string]any{}}},
				"prompt_tokens": 1, "completion_tokens": 1,
			}, nil
		}),
	})
	// The panic is a tool failure like any other: Rust shows it to the model (tool_errors "report").
	if err != nil || len(seen) != 1 || seen[0] != "Error executing tool 'explode': explode callback panicked: tool callback boom" {
		t.Fatalf("tool callback panic: err=%v model saw %q", err, seen)
	}
}

// TestAgentRequestPlanningOwnsDuplicateToolValidation. The same Rust validation is asserted where a generated-SDK user
// meets it: on the run itself, and on the planner operation. No request preparation is done in Go.
func TestPortDuplicateToolValidationIsOwnedByRust(t *testing.T) {
	c := open(t)
	tools := []map[string]any{
		{"name": "lookup", "parameters": map[string]any{"type": "object"}},
		{"name": "lookup", "parameters": map[string]any{"type": "object"}},
	}
	modelCalls := 0
	_, err := c.RunRaw(context.Background(), ish.AgentRequest{
		Request: ptRequest(t, map[string]any{"agent_name": "go-dup", "user_prompt": "u", "tools": tools}),
		Model: ptModel(func(map[string]any) (map[string]any, error) {
			modelCalls++
			return map[string]any{"content": "c", "tool_calls": []any{}, "prompt_tokens": 1, "completion_tokens": 1}, nil
		}),
	})
	if err == nil || err.Error() != "Duplicate tool name: lookup" || modelCalls != 0 {
		t.Fatalf("duplicate tool validation did not come from Rust before the model ran: %v (model calls %d)", err, modelCalls)
	}
	_, err = c.AgentRequestPlan(ish.AgentRequestPlanRequest{Tools: tools})
	if err == nil || err.Error() != "Duplicate tool name: lookup" {
		t.Fatalf("duplicate tool validation did not come from Rust planner: %v", err)
	}
}

func ptAsyncJobs(t *testing.T, c *ish.Client, dbPath string) string {
	t.Helper()
	req := ish.AsyncJobsCreateRequest{}
	if dbPath != "" {
		req.DbPath = &dbPath
	}
	created, err := c.AsyncJobsCreate(req)
	if err != nil {
		t.Fatal(err)
	}
	handle := created.Handle
	if handle == "" {
		t.Fatalf("async_jobs.create returned no handle: %+v", created)
	}
	return handle
}

func ptLaunch(t *testing.T, c *ish.Client, handle, prompt string) string {
	t.Helper()
	job, err := c.AsyncJobsLaunch(ish.AsyncJobsLaunchRequest{Handle: handle, SubagentName: ptr("worker"), Prompt: &prompt})
	if err != nil || job.Job.JobId == "" {
		t.Fatalf("launch=%+v err=%v", job, err)
	}
	return job.Job.JobId
}

func ptStr(p *string) string {
	if p == nil {
		return "<nil>"
	}
	return *p
}

// TestAsyncJobCallbackResultUsesRustTerminalTransitions
func TestPortAsyncJobCallbackResultUsesRustTerminalTransitions(t *testing.T) {
	c := open(t)
	store := ptAsyncJobs(t, c, "")
	defer c.CloseHandle(store)

	jobID := ptLaunch(t, c, store, "finish")
	if result, err := c.AsyncJobsCallbackResult(ish.AsyncJobsCallbackResultRequest{Handle: store, JobId: jobID, Result: ptr("done"), Cancelled: ptr(false)}); err != nil || result.Status != "completed" {
		t.Fatalf("success callback transition failed: %+v %v", result, err)
	}
	completed, err := c.AsyncJobsGet(ish.AsyncJobsGetRequest{Handle: store, JobId: &jobID})
	if err != nil || completed.Job == nil || completed.Job.Status != "completed" || ptStr(completed.Job.Result) != "done" {
		t.Fatalf("unexpected completed callback result: job=%+v err=%v", completed, err)
	}
	if result, err := c.AsyncJobsCallbackResult(ish.AsyncJobsCallbackResultRequest{Handle: store, JobId: jobID, Result: ptr("late"), Cancelled: ptr(false)}); err != nil || result.Updated {
		t.Fatalf("late callback should be ignored by Rust: %+v %v", result, err)
	}
	completed, err = c.AsyncJobsGet(ish.AsyncJobsGetRequest{Handle: store, JobId: &jobID})
	if err != nil || completed.Job == nil || ptStr(completed.Job.Result) != "done" {
		t.Fatalf("late callback overwrote terminal result: %+v %v", completed, err)
	}

	cancelled := ptLaunch(t, c, store, "cancel")
	if result, err := c.AsyncJobsCallbackResult(ish.AsyncJobsCallbackResultRequest{Handle: store, JobId: cancelled, Cancelled: ptr(true)}); err != nil || result.Status != "cancelled" {
		t.Fatalf("cancel callback transition failed: %+v %v", result, err)
	}
	job, err := c.AsyncJobsGet(ish.AsyncJobsGetRequest{Handle: store, JobId: &cancelled})
	if err != nil || job.Job == nil || job.Job.Status != "cancelled" {
		t.Fatalf("unexpected cancellation callback result: job=%+v err=%v", job, err)
	}
}

// TestCoverageAsyncJobStoreUnclaimedTransitionsAndList
func TestPortAsyncJobStoreUnclaimedTransitionsAndList(t *testing.T) {
	c := open(t)
	store := ptAsyncJobs(t, c, "")
	defer c.CloseHandle(store)
	a := ptLaunch(t, c, store, "alpha")
	b := ptLaunch(t, c, store, "beta")
	updated, err := c.AsyncJobsUpdate(ish.AsyncJobsUpdateRequest{Handle: store, JobId: &a, Message: ptr("focus")})
	if err != nil || !strings.Contains(updated.Job.Prompt, "focus") {
		t.Fatalf("update=%+v err=%v", updated, err)
	}
	done, err := c.AsyncJobsComplete(ish.AsyncJobsCompleteRequest{Handle: store, JobId: &a, Result: ptr("finished")})
	if err != nil || done.Job.Status != "completed" || ptStr(done.Job.Result) != "finished" {
		t.Fatalf("complete=%+v err=%v", done, err)
	}
	failed, err := c.AsyncJobsFail(ish.AsyncJobsFailRequest{Handle: store, JobId: &b, Error: ptr("kaput")})
	if err != nil || failed.Job.Status != "failed" || ptStr(failed.Job.Error) != "kaput" {
		t.Fatalf("fail=%+v err=%v", failed, err)
	}
	jobs, err := c.AsyncJobsList(ish.AsyncJobsListRequest{Handle: store})
	if err != nil || len(jobs.Jobs) != 2 {
		t.Fatalf("list=%+v err=%v", jobs, err)
	}
	statuses := map[string]bool{}
	for _, job := range jobs.Jobs {
		statuses[job.Status] = true
	}
	if !statuses["completed"] || !statuses["failed"] {
		t.Fatalf("unexpected statuses %#v", statuses)
	}
	if claimed, err := c.AsyncJobsClaim(ish.AsyncJobsClaimRequest{Handle: store, WorkerId: "w", LeaseSeconds: 30}); err == nil || (claimed != nil && claimed.Job != nil) {
		t.Fatalf("in-memory stores cannot lease jobs, got %+v err=%v", claimed, err)
	}
}

// TestCoverageAsyncJobStoreClaimedLifecycle
func TestPortAsyncJobStoreClaimedLifecycle(t *testing.T) {
	c := open(t)
	store := ptAsyncJobs(t, c, filepath.Join(t.TempDir(), "jobs.sqlite"))
	defer c.CloseHandle(store)
	for _, prompt := range []string{"one", "two", "three", "four", "five"} {
		ptLaunch(t, c, store, prompt)
	}
	claim := func(worker string) (string, string) {
		t.Helper()
		claimed, err := c.AsyncJobsClaim(ish.AsyncJobsClaimRequest{Handle: store, WorkerId: worker, LeaseSeconds: 60})
		if err != nil || claimed.Job == nil {
			t.Fatalf("claim=%+v err=%v", claimed, err)
		}
		lease, _ := claimed.Job["claim"].(map[string]any)
		token, _ := lease["token"].(string)
		if token == "" || lease["worker_id"] != worker {
			t.Fatalf("bad lease %#v", claimed.Job)
		}
		id, _ := claimed.Job["job_id"].(string)
		return id, token
	}
	id, token := claim("w1")
	renewed, err := c.AsyncJobsRenew(ish.AsyncJobsRenewRequest{Handle: store, JobId: id, WorkerId: "w1", ClaimToken: token, LeaseSeconds: 120})
	if err != nil || renewed.Job["status"] != "running" {
		t.Fatalf("renew=%+v err=%v", renewed, err)
	}
	done, err := c.AsyncJobsCompleteClaimed(ish.AsyncJobsCompleteClaimedRequest{Handle: store, JobId: id, WorkerId: "w1", ClaimToken: token, Result: "ok"})
	if err != nil || done.Job["status"] != "completed" || done.Job["result"] != "ok" {
		t.Fatalf("complete claimed=%+v err=%v", done, err)
	}
	id, token = claim("w6")
	upd, err := c.AsyncJobsUpdateClaimed(ish.AsyncJobsUpdateClaimedRequest{Handle: store, JobId: id, WorkerId: "w6", ClaimToken: token, Message: "extra"})
	if prompt, _ := upd.Job["prompt"].(string); err != nil || !strings.Contains(prompt, "extra") {
		t.Fatalf("update claimed=%+v err=%v", upd, err)
	}
	id, token = claim("w2")
	failed, err := c.AsyncJobsFailClaimed(ish.AsyncJobsFailClaimedRequest{Handle: store, JobId: id, WorkerId: "w2", ClaimToken: token, Error: "bad"})
	if err != nil || failed.Job["status"] != "failed" || failed.Job["error"] != "bad" {
		t.Fatalf("fail claimed=%+v err=%v", failed, err)
	}
	id, token = claim("w3")
	cancelled, err := c.AsyncJobsCancelClaimed(ish.AsyncJobsCancelClaimedRequest{Handle: store, JobId: id, WorkerId: "w3", ClaimToken: token})
	if err != nil || cancelled.Job["status"] != "cancelled" {
		t.Fatalf("cancel claimed=%+v err=%v", cancelled, err)
	}
	id, token = claim("w4")
	if released, err := c.AsyncJobsRelease(ish.AsyncJobsReleaseRequest{Handle: store, JobId: id, WorkerId: "w4", ClaimToken: token}); err != nil || !released.Released {
		t.Fatalf("release=%+v err=%v", released, err)
	}
	again, token2 := claim("w5")
	if again != id || token2 == token {
		t.Fatalf("released job should be reclaimable with a new lease: id=%s again=%s", id, again)
	}
}

// TestCoverageAsyncJobStoreReconcilesInterruptedJobs
func TestPortAsyncJobStoreReconcilesInterruptedJobs(t *testing.T) {
	c := open(t)
	db := filepath.Join(t.TempDir(), "jobs.sqlite")
	store := ptAsyncJobs(t, c, db)
	id := ptLaunch(t, c, store, "maybe did external work")
	if err := c.CloseHandle(store); err != nil {
		t.Fatal(err)
	}
	reopened := ptAsyncJobs(t, c, db)
	defer c.CloseHandle(reopened)
	recovered, err := c.AsyncJobsGet(ish.AsyncJobsGetRequest{Handle: reopened, JobId: &id})
	if err != nil || recovered.Job == nil || recovered.Job.Status != "interrupted" {
		t.Fatalf("recovered=%+v err=%v", recovered, err)
	}
	if _, err := c.AsyncJobsReconcile(ish.AsyncJobsReconcileRequest{Handle: reopened, JobId: id, Outcome: "bogus", Detail: "x"}); err == nil {
		t.Fatal("Rust must reject unknown reconcile outcomes")
	}
	reconciled, err := c.AsyncJobsReconcile(ish.AsyncJobsReconcileRequest{Handle: reopened, JobId: id, Outcome: "completed", Detail: "verified externally"})
	if err != nil {
		t.Fatal(err)
	}
	if job := reconciled.Job; job.Status != "completed" || job.Result == nil || *job.Result != "verified externally" {
		t.Fatalf("reconciled=%#v", reconciled.Job)
	}
}

// TestCoverageAsyncJobStoreCancelMarksJobCancelled
func TestPortAsyncJobStoreCancelMarksJobCancelled(t *testing.T) {
	c := open(t)
	store := ptAsyncJobs(t, c, "")
	defer c.CloseHandle(store)
	id := ptLaunch(t, c, store, "gamma")
	cancelled, err := c.AsyncJobsCancel(ish.AsyncJobsCancelRequest{Handle: store, JobId: &id})
	if err != nil || cancelled.Job.Status != "cancelled" {
		t.Fatalf("cancel=%+v err=%v", cancelled, err)
	}
}

// TestPersistenceAndRunnerCheckpointRustOperations (RunnerCheckpointStore part; the persistence part is
// TestFacadeAPersistenceIntentsAndDurableAck).
func TestPortRunnerCheckpointGetMissing(t *testing.T) {
	c := open(t)
	checkpoints, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{Path: ptr(filepath.Join(t.TempDir(), "cp.sqlite"))})
	if err != nil {
		t.Fatalf("persistence.create failed: %v", err)
	}
	defer checkpoints.Close()
	got, err := c.RunnerCheckpointGet(ish.RunnerCheckpointGetRequest{Handle: checkpoints.Handle, RunId: "missing"})
	if err != nil || got.Checkpoint != nil {
		t.Fatalf("expected missing checkpoint, got %+v err=%v", got, err)
	}
}

// TestDurableWorkflowUsesRustDefaultPersistenceMode: NewDurableWorkflow(client, id, "") was persistence.create
// with no path and no mode.
func TestPortPersistenceCreateWithoutPathUsesRustDefaultMode(t *testing.T) {
	c := open(t)
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{})
	if err != nil {
		t.Fatalf("persistence.create with omitted path should use Rust's in-memory default: %v", err)
	}
	if err := store.Close(); err != nil {
		t.Fatal(err)
	}
}

// TestCoverageApprovalResumeInspectFinishAndReconcile (inspect/begin/finish part; the reconcile part is
// TestFacadeAPersistenceReconcileUncertainResume).
func TestPortApprovalResumeInspectBeginFinish(t *testing.T) {
	c := open(t)
	store := facAPersistence(t, c, filepath.Join(t.TempDir(), "p.sqlite"))
	snapshot := map[string]any{
		"snapshot_id": "snap_resume", "trace_id": "tr_resume", "status": "pending_approval", "step_index": 0,
		"history_json":         "[]",
		"pending_actions_json": `[{"id":"call_1","name":"write","arguments":{}}]`,
	}
	if err := store.SaveSnapshot(ish.PersistenceSnapshotSaveRequest{SnapshotId: ptr("snap_resume"), Payload: snapshot}); err != nil {
		t.Fatal(err)
	}
	inspected, err := c.ApprovalResumeInspect(ish.ApprovalResumeInspectRequest{Handle: store.Handle, SnapshotId: "snap_resume"})
	if err != nil {
		t.Fatal(err)
	}
	if inspected.Snapshot["status"] != "pending_approval" || inspected.Blocked {
		t.Fatalf("unexpected inspection %+v", inspected)
	}
	if _, err := c.ApprovalResumeInspect(ish.ApprovalResumeInspectRequest{Handle: store.Handle, SnapshotId: "absent"}); err == nil {
		t.Fatal("expected error for missing snapshot")
	}
	begun, err := c.ApprovalResumeBegin(ish.ApprovalResumeBeginRequest{Handle: store.Handle, SnapshotId: "snap_resume"})
	if err != nil {
		t.Fatal(err)
	}
	if begun.ClaimToken == "" {
		t.Fatalf("no claim token: %+v", begun)
	}
	finished, err := c.ApprovalResumeFinish(ish.ApprovalResumeFinishRequest{Handle: store.Handle, SnapshotId: "snap_resume", ClaimToken: begun.ClaimToken, Status: "completed"})
	if err != nil || !finished.Finished {
		t.Fatalf("finish=%+v err=%v", finished, err)
	}
	claim, err := store.GetResumeClaim(ish.PersistenceSnapshotGetResumeClaimRequest{SnapshotId: "snap_resume"})
	if err != nil || claim == nil || claim.Status != "completed" {
		t.Fatalf("claim=%+v err=%v", claim, err)
	}

	// A second snapshot left uncertain through approval.resume.* is reconciled by Rust once the process is stopped.
	snapshot["snapshot_id"] = "snap_uncertain"
	if err := store.SaveSnapshot(ish.PersistenceSnapshotSaveRequest{SnapshotId: ptr("snap_uncertain"), Payload: snapshot}); err != nil {
		t.Fatal(err)
	}
	begun, err = c.ApprovalResumeBegin(ish.ApprovalResumeBeginRequest{Handle: store.Handle, SnapshotId: "snap_uncertain"})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := c.ApprovalResumeFinish(ish.ApprovalResumeFinishRequest{Handle: store.Handle, SnapshotId: "snap_uncertain", ClaimToken: begun.ClaimToken, Status: "uncertain"}); err != nil {
		t.Fatal(err)
	}
	reconcile := ish.PersistenceSnapshotReconcileResumeRequest{
		SnapshotId: "snap_uncertain", Resolution: ish.PersistenceSnapshotReconcileResumeRequestResolutionRetry, SafeToRetry: ptr(true),
	}
	if ok, err := store.ReconcileResume(reconcile); err != nil || ok {
		t.Fatalf("running process must block reconcile: ok=%v err=%v", ok, err)
	}
	reconcile.ProcessStopped = true
	if ok, err := store.ReconcileResume(reconcile); err != nil || !ok {
		t.Fatalf("reconcile ok=%v err=%v", ok, err)
	}
	claim, err = store.GetResumeClaim(ish.PersistenceSnapshotGetResumeClaimRequest{SnapshotId: "snap_uncertain"})
	if err != nil || claim == nil || claim.Status != "retry_authorized" {
		t.Fatalf("claim after reconcile: %+v err=%v", claim, err)
	}
}

// TestCoverageDurableWorkflowRunStepAndReconcileClaim
func TestPortDurableWorkflowRunStepAndReconcileClaim(t *testing.T) {
	c := open(t)
	store := facAPersistence(t, c, filepath.Join(t.TempDir(), "p.sqlite"))
	step := func(name, operation string, input any) (*ish.WorkflowRunStepResponse, error) {
		return c.WorkflowRunStep(ish.WorkflowRunStepRequest{
			Handle: store.Handle, WorkflowId: ptr("wf-coverage"), StepName: &name, Operation: operation, Input: input,
		})
	}
	out, err := step("hash", "crypto.sha256", map[string]any{"text": "hello"})
	if err != nil {
		t.Fatal(err)
	}
	if out.Status != "completed" {
		t.Fatalf("unexpected step outcome %+v", out)
	}
	digest, _ := out.Output.(map[string]any)
	if digest["sha256"] != "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824" {
		t.Fatalf("unexpected digest %+v", out)
	}
	if _, err := step("bad", "agent.run", map[string]any{}); err == nil {
		t.Fatal("Rust must reject recursive agent.run steps")
	}

	_, err = c.WorkflowCallbackStepRunHandler(context.Background(), ish.WorkflowCallbackStepRunRequest{
		Handle: store.Handle, WorkflowId: "wf-coverage", StepName: "charge", StepKey: "charge-1", Input: map[string]any{"amount": 7},
	}, func(context.Context, any) (any, error) { return nil, errors.New("boom") })
	if err == nil {
		t.Fatal("expected host step failure")
	}
	res, err := c.WorkflowReconcileClaim(ish.WorkflowReconcileClaimRequest{
		Handle: store.Handle, WorkflowId: "wf-coverage", StepName: "charge", StepKey: "charge-1",
		Resolution: "completed", Output: map[string]any{"receipt": "r-1"}, ProcessStopped: true, SafeToRetry: ptr(false),
	})
	if err != nil {
		t.Fatal(err)
	}
	if !res.Resolved || res.Resolution != "completed" {
		t.Fatalf("unexpected reconcile result %+v", res)
	}
	steps, err := store.GetWorkflowSteps(ish.PersistenceWorkflowStepsRequest{WorkflowId: ptr("wf-coverage")})
	if err != nil {
		t.Fatal(err)
	}
	for _, claim := range steps.ExecutionClaims {
		if claim.StepKey == "charge-1" && claim.Status == "completed" {
			return
		}
	}
	t.Fatalf("claim was not completed: %+v", steps.ExecutionClaims)
}

// TestMutationDurableWorkflowStepKeyApproveReject
func TestPortDurableWorkflowStepKeyApproveReject(t *testing.T) {
	c := open(t)
	store := facAPersistence(t, c, filepath.Join(t.TempDir(), "m.sqlite"))
	key, err := c.WorkflowStepKey(ish.WorkflowStepKeyRequest{StepName: "hash", Position: ptr(int64(0)), Input: map[string]any{"text": "x"}})
	if err != nil || len(key.StepKey) < 8 || key.StepKey == "~MUTATED" {
		t.Fatalf("key=%+v err=%v", key, err)
	}
	other, err := c.WorkflowStepKey(ish.WorkflowStepKeyRequest{StepName: "hash", Position: ptr(int64(1)), Input: map[string]any{"text": "x"}})
	if err != nil || other.StepKey == key.StepKey {
		t.Fatalf("position must change the key: %+v %+v err=%v", key, other, err)
	}
	for _, step := range []string{"approve-me", "reject-me"} {
		out, err := c.WorkflowRunStep(ish.WorkflowRunStepRequest{
			Handle: store.Handle, WorkflowId: ptr("wf-ar"), StepName: &step, Operation: "crypto.sha256",
			Input: map[string]any{"text": step}, RequiresApproval: ptr(true),
		})
		if err != nil || out.Status != "pending_approval" || out.SnapshotId == nil {
			t.Fatalf("pending step %s: %+v err=%v", step, out, err)
		}
		want, acknowledged := "approved", false
		if step == "approve-me" {
			var res *ish.WorkflowApproveResponse
			if res, err = c.WorkflowApprove(ish.WorkflowApproveRequest{Handle: store.Handle, SnapshotId: *out.SnapshotId}); err == nil {
				acknowledged = res.Approved
			}
		} else {
			want = "rejected"
			var res *ish.WorkflowRejectResponse
			if res, err = c.WorkflowReject(ish.WorkflowRejectRequest{Handle: store.Handle, SnapshotId: *out.SnapshotId, Feedback: ptr("nope")}); err == nil {
				acknowledged = res.Rejected
			}
		}
		if err != nil || !acknowledged {
			t.Fatalf("step %s: acknowledged=%v err=%v", step, acknowledged, err)
		}
		row, err := store.GetStep(ish.PersistenceStepGetRequest{SnapshotId: out.SnapshotId})
		if err != nil || row == nil {
			t.Fatalf("step %s: %+v err=%v", step, row, err)
		}
		if row.Status != want {
			t.Fatalf("step %s status=%v want %s", step, row.Status, want)
		}
	}
}

// TestTransactionalSideEffectUsesRustRunnerForReplayAndStatusRecovery. The old TransactionalSideEffectSupport
// served Rust's tool callback: the reserved name "__ish_status_lookup" went to the status lookup, the tool name
// to execute. The test serves the same callback through the generated entry point.
func TestPortTransactionalSideEffectUsesRustRunnerForReplayAndStatusRecovery(t *testing.T) {
	c := open(t)
	store := facAPersistence(t, c, filepath.Join(t.TempDir(), "side-effects.sqlite"))
	ctx := context.Background()
	type sideEffect struct {
		intentID, key, tool, tier string
		arguments                 map[string]any
	}
	run := func(req sideEffect, execute func(args map[string]any) (any, error), status func() (any, error)) (any, error) {
		raw, err := c.TransactionalSideEffectRun(ctx, ish.TransactionalSideEffectRunRequest{
			Handle: store.Handle, IntentId: req.intentID, StepId: "step", IdempotencyKey: req.key,
			ToolName: req.tool, CapabilityTier: ish.TransactionalSideEffectRunRequestCapabilityTier(req.tier), Arguments: req.arguments,
		}, ish.Handlers{"*": func(_ context.Context, name, argumentsJSON string) (string, error) {
			var args map[string]any
			_ = json.Unmarshal([]byte(argumentsJSON), &args)
			var value any
			var err error
			switch {
			case name == "__ish_status_lookup" && status == nil:
				err = errors.New("Status lookup required but not provided")
			case name == "__ish_status_lookup":
				value, err = status()
			case name != req.tool:
				err = errors.New("unexpected side-effect callback '" + name + "'")
			default:
				value, err = execute(args)
			}
			if err != nil {
				return "", err
			}
			out, err := json.Marshal(value)
			return string(out), err
		}})
		if err != nil {
			return nil, err
		}
		var data any
		return data, json.Unmarshal(*raw, &data)
	}
	object := func(v any) map[string]any { m, _ := v.(map[string]any); return m }

	executions := 0
	stable := sideEffect{intentID: "go-runner-stable", key: "go-runner-key", tool: "charge", tier: "StableIdempotency", arguments: map[string]any{"amount": 7}}
	execute := func(args map[string]any) (any, error) {
		executions++
		return map[string]any{"charged": args["amount"]}, nil
	}
	first, err := run(stable, execute, nil)
	if err != nil || object(first)["charged"] == nil {
		t.Fatalf("first execute result=%v err=%v", first, err)
	}
	replay, err := run(stable, execute, nil)
	if err != nil || object(replay)["charged"] == nil || executions != 1 {
		t.Fatalf("replay result=%v executions=%d err=%v", replay, executions, err)
	}

	seed := func(intentID, key string) sideEffect {
		t.Helper()
		if _, err := store.SaveIntent(ish.PersistenceIntentSaveRequest{Intent: ish.PersistenceIntentSaveRequestIntent{
			IntentId: intentID, StepId: "step", IdempotencyKey: key, ToolName: "transfer", ArgumentsJson: "{}",
			CapabilityTier: ptr(ish.PersistenceIntentSaveRequestIntentCapabilityTier("StatusLookup")),
			Status:         ptr(ish.PersistenceIntentSaveRequestIntentStatus("PendingIntent")),
		}}); err != nil {
			t.Fatal(err)
		}
		if _, err := store.UpdateIntentStatus(ish.PersistenceIntentUpdateRequest{IntentId: &intentID, Status: ptr(ish.PersistenceIntentUpdateRequestStatus("CommittedIntent"))}); err != nil {
			t.Fatal(err)
		}
		return sideEffect{intentID: intentID, key: key, tool: "transfer", tier: "StatusLookup", arguments: map[string]any{}}
	}
	statusExecutions := 0
	resolved, err := run(seed("go-runner-status", "go-runner-status-key"),
		func(map[string]any) (any, error) { statusExecutions++; return "wrong", nil },
		func() (any, error) { return map[string]any{"settled": true}, nil })
	if err != nil || object(resolved)["settled"] != true || statusExecutions != 0 {
		t.Fatalf("found status result=%v executions=%d err=%v", resolved, statusExecutions, err)
	}
	missResult, err := run(seed("go-runner-miss", "go-runner-miss-key"),
		func(map[string]any) (any, error) { statusExecutions++; return map[string]any{"retried": true}, nil },
		func() (any, error) { return nil, nil })
	if err != nil || object(missResult)["retried"] != true || statusExecutions != 1 {
		t.Fatalf("miss result=%v executions=%d err=%v", missResult, statusExecutions, err)
	}
	executedAfterUncertain := false
	_, err = run(seed("go-runner-manual", "go-runner-manual-key"),
		func(map[string]any) (any, error) { executedAfterUncertain = true; return nil, nil },
		func() (any, error) { return nil, errors.New("provider unavailable") })
	if executedAfterUncertain {
		t.Fatal("execute must not run after uncertain lookup")
	}
	if err == nil {
		t.Fatal("expected manual reconciliation error")
	}
	intent, getErr := store.GetIntent(ish.PersistenceIntentGetRequest{IntentId: ptr("go-runner-manual")})
	if getErr != nil || intent == nil || intent.Status != "ManualReconciliationRequired" {
		t.Fatalf("intent=%+v err=%v", intent, getErr)
	}
}
