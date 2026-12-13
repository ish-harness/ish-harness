package tests

// The 0.1.2 Go classes restored as generated facades (sdks/c/abi/facades.json): DurableWorkflow (operations, host
// steps, the graph builder, Run with cancellation and the opt-in pending-approval error), RunnerCheckpointStore,
// ProgressiveContext, BoundedMailbox, ContextOffloader, PromptCache and RemoteAgent. Behaviour is Rust's; these tests
// prove each facade fills the handle and constructor fields and hands Rust's answers back.

import (
	"context"
	"errors"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func newWorkflow(t *testing.T, id string) *ish.DurableWorkflow {
	t.Helper()
	w, err := ish.NewDurableWorkflow(open(t), id, ish.PersistenceCreateRequest{Path: ptr(filepath.Join(t.TempDir(), "wf.sqlite"))}, nil)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = w.Close() })
	return w
}

func TestDurableWorkflowGraphRunsBlockingAndAsyncHandlers(t *testing.T) {
	w := newWorkflow(t, "graph-1")
	var named atomic.Int32
	if w.WorkflowId() != "graph-1" || w.Handle == "" {
		t.Fatalf("workflow id %q handle %q", w.WorkflowId(), w.Handle)
	}
	w.Entry("a").
		AddStep("a", ish.ExecutorFunc(func(context.Context, any) (any, error) { return map[string]any{"a": 1}, nil }), nil).
		AddStep("b", ish.AsyncExecutorFunc(func(context.Context, any) *ish.Future[any] { named.Add(1); return pending[any](map[string]any{"b": 2}) }), nil).
		AddMapStep("m", ish.ExecutorFunc(func(_ context.Context, in any) (any, error) { return in, nil }), "items", "mapped", 2, nil).
		AddEdge("a", "b").AddEdge("b", "m").AddEdge("m", "END").
		SetReducer("a", ish.StateReducerReplace).MaxSteps(10).CompensateOnFailure(false)
	v, err := w.Validate()
	if err != nil || !v.Valid || v.NodeCount != 3 {
		t.Fatalf("Validate = %+v, %v", v, err)
	}
	out, err := w.RunAsync(context.Background(), map[string]any{"items": []any{1, 2}}).Wait()
	if err != nil {
		t.Fatal(err)
	}
	state, _ := out.State.(map[string]any)
	if out.Status != ish.WorkflowGraphRunResponseStatusCompleted || named.Load() != 1 || state["b"] == nil || state["mapped"] == nil {
		t.Fatalf("run = %+v (named=%d)", out, named.Load())
	}
}

func TestDurableWorkflowStepNeedsAHandler(t *testing.T) {
	w := newWorkflow(t, "graph-unserved")
	defer func() {
		if recover() == nil {
			t.Fatal("want a panic for a step without a handler")
		}
	}()
	w.Entry("a").AddStep("a", nil, nil)
}

// Cancelling ctx during step one: Rust starts no further step and fails the run with its own error.
func TestDurableWorkflowRunCancellationStopsBeforeTheNextStep(t *testing.T) {
	w := newWorkflow(t, "graph-cancel")
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	var later atomic.Int32
	w.Entry("one").
		AddStep("one", ish.ExecutorFunc(func(context.Context, any) (any, error) { cancel(); return map[string]any{"one": 1}, nil }), nil).
		AddStep("two", ish.ExecutorFunc(func(context.Context, any) (any, error) { later.Add(1); return map[string]any{}, nil }), nil).
		AddEdge("one", "two").AddEdge("two", "END")
	_, err := w.Run(ctx, map[string]any{})
	if err == nil || !strings.Contains(err.Error(), "workflow graph cancelled") {
		t.Fatalf("want Rust's workflow graph cancellation, got %v", err)
	}
	if later.Load() != 0 {
		t.Fatal("step two ran after cancellation")
	}
}

func gatedWorkflow(t *testing.T, id string) *ish.DurableWorkflow {
	w := newWorkflow(t, id)
	approval := true
	w.Entry("review").
		AddStep("review", ish.ExecutorFunc(func(context.Context, any) (any, error) { return map[string]any{"ok": true}, nil }), &ish.WorkflowStepOptions{RequiresApproval: &approval}).
		AddEdge("review", "END")
	return w
}

func TestDurableWorkflowPendingApprovalIsReturnedByDefault(t *testing.T) {
	out, err := gatedWorkflow(t, "graph-pending").Run(context.Background(), map[string]any{})
	if err != nil || out.Status != ish.WorkflowGraphRunResponseStatusPendingApproval || out.Approval == nil {
		t.Fatalf("run = %+v, %v", out, err)
	}
}

func TestDurableWorkflowRaiseOnPendingApproval(t *testing.T) {
	w := gatedWorkflow(t, "graph-raise").RaiseOnPendingApproval(true)
	out, err := w.Run(context.Background(), map[string]any{})
	var approval *ish.ApprovalRequiredError
	if !errors.As(err, &approval) || out != nil {
		t.Fatalf("want only *ApprovalRequiredError, got %#v (out %+v)", err, out)
	}
	// Rust's error: its text and the workflow details.
	if err.Error() != "Approval required: "+approval.Reason || approval.SnapshotID == "" || approval.StepName != "review" ||
		approval.Action["name"] != "review" || approval.Reason == "" {
		t.Fatalf("approval error %+v (%v)", approval, err)
	}
	if err := w.Approve(ish.WorkflowApproveRequest{SnapshotId: approval.SnapshotID}); err != nil {
		t.Fatal(err)
	}
}

func TestDurableWorkflowHostStepsStepsAndClaims(t *testing.T) {
	c := open(t)
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	w, err := ish.NewDurableWorkflow(nil, "host-steps", ish.PersistenceCreateRequest{}, store)
	if err != nil {
		t.Fatal(err)
	}
	key, err := w.StepKey(ish.WorkflowStepKeyRequest{StepName: "charge", Position: ptr(int64(0)), Input: map[string]any{"amount": 3}})
	if err != nil || key == "" {
		t.Fatalf("StepKey = %q, %v", key, err)
	}
	var calls atomic.Int32
	run := func() (*ish.WorkflowCallbackStepRunResponse, error) {
		return w.RunHostStep(context.Background(), ish.WorkflowCallbackStepRunRequest{StepName: "charge", StepKey: key, Input: map[string]any{"amount": 3}},
			ish.ExecutorFunc(func(context.Context, any) (any, error) { calls.Add(1); return map[string]any{"charged": 3}, nil }))
	}
	if out, err := run(); err != nil || out.Status != "completed" {
		t.Fatalf("RunHostStep = %+v, %v", out, err)
	}
	if out, err := run(); err != nil || calls.Load() != 1 {
		t.Fatalf("replay = %+v, %v; callback ran %d times", out, err, calls.Load())
	}
	steps, err := w.Steps(ish.PersistenceWorkflowStepsRequest{})
	if err != nil || len(steps) == 0 || steps[0].StepName != "charge" || steps[0].WorkflowId != "host-steps" {
		t.Fatalf("Steps = %+v, %v", steps, err)
	}
	if _, err := w.ExecutionClaims(ish.PersistenceWorkflowStepsRequest{}); err != nil {
		t.Fatal(err)
	}
	// A borrowed handle stays open after Close.
	if err := w.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := store.Flush(); err != nil {
		t.Fatalf("the store's handle was released by the borrowing workflow: %v", err)
	}
	if _, err := ish.NewDurableWorkflow(nil, "x", ish.PersistenceCreateRequest{}, nil); err == nil {
		t.Fatal("a nil store must be rejected")
	}
}

// A cancelled ctx reaches the host step's Rust token: the step is not run.
func TestDurableWorkflowRunHostStepHonoursCancelledContext(t *testing.T) {
	w := newWorkflow(t, "host-cancel")
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	var calls atomic.Int32
	_, err := w.RunHostStep(ctx, ish.WorkflowCallbackStepRunRequest{StepName: "s", StepKey: "s-1"},
		ish.ExecutorFunc(func(context.Context, any) (any, error) { calls.Add(1); return 1, nil }))
	if err == nil {
		t.Fatal("want a cancelled host step to fail")
	}
	if calls.Load() != 0 {
		t.Fatal("the host step ran although ctx was already cancelled")
	}
}

func TestDurableWorkflowOperationsAndRejection(t *testing.T) {
	w := newWorkflow(t, "ops")
	policy, err := w.RetryPolicy(ish.WorkflowRetryPolicyRequest{Retries: ptr(int64(2))})
	if err != nil || policy.MaxAttempts != 3 {
		t.Fatalf("RetryPolicy = %+v, %v", policy, err)
	}
	decision, err := w.DecideStep(ish.WorkflowStepDecisionRequest{Input: 1, RequiresApproval: ptr(true)})
	if err != nil || decision.Decision == "" {
		t.Fatalf("DecideStep = %+v, %v", decision, err)
	}
	step, err := w.RunStep(ish.WorkflowRunStepRequest{StepName: ptr("cache"), StepKey: ptr("cache-1"), Operation: "model.cacheable_text", Input: map[string]any{"content": "hi"}})
	if err != nil || step.Status != "completed" {
		t.Fatalf("RunStep = %+v, %v", step, err)
	}
	gated, err := w.RunHostStep(context.Background(), ish.WorkflowCallbackStepRunRequest{StepName: "g", StepKey: "g-1", RequiresApproval: ptr(true)},
		ish.ExecutorFunc(func(context.Context, any) (any, error) { return 1, nil }))
	if err != nil || gated.SnapshotId == nil {
		t.Fatalf("gated = %+v, %v", gated, err)
	}
	if err := w.Reject(ish.WorkflowRejectRequest{SnapshotId: *gated.SnapshotId, Feedback: ptr("no")}); err != nil {
		t.Fatal(err)
	}
}

func TestRunnerCheckpointStoreOwnsItsHandle(t *testing.T) {
	c := open(t)
	store, err := ish.NewRunnerCheckpointStore(c, ish.PersistenceCreateRequest{Path: ptr(filepath.Join(t.TempDir(), "cp.sqlite"))}, nil)
	if err != nil {
		t.Fatal(err)
	}
	if cp, err := store.Get(ish.RunnerCheckpointGetRequest{RunId: "missing"}); err != nil || cp != nil {
		t.Fatalf("Get(missing) = %+v, %v", cp, err)
	}
	if err := store.Flush(); err != nil {
		t.Fatal(err)
	}
	if err := store.Close(); err != nil {
		t.Fatal(err)
	}
	if err := store.Close(); err != nil {
		t.Fatalf("a second Close must be a no-op: %v", err)
	}
	if _, err := c.PersistenceFlush(ish.PersistenceFlushRequest{Handle: store.Handle}); err == nil {
		t.Fatal("Close did not release the owned handle")
	}
}

func TestProgressiveContextOffersOnlyTheBlackboardTool(t *testing.T) {
	c := open(t)
	store, err := ish.NewContextStore(c, ish.ContextCreateRequest{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	p, err := ish.NewProgressiveContext(store, ptr("notes"))
	if err != nil || *p.DefaultKey() != "notes" {
		t.Fatalf("NewProgressiveContext = %v", err)
	}
	all, err := store.AgentTools(ish.ContextAgentToolsRequest{})
	if err != nil {
		t.Fatal(err)
	}
	tools, err := p.GetTools(ish.ContextAgentToolsRequest{})
	if err != nil || len(tools) == 0 || len(tools) >= len(all) {
		t.Fatalf("GetTools = %d tools (all %d), %v", len(tools), len(all), err)
	}
	if again, err := p.AgentTools(ish.ContextAgentToolsRequest{}); err != nil || len(again) != len(tools) {
		t.Fatalf("AgentTools = %d, %v", len(again), err)
	}
}

func TestBoundedMailboxEnforcesRustQuota(t *testing.T) {
	c := open(t)
	m, err := ish.NewBoundedMailbox(c, ish.EventsMailboxCreateRequest{MaxQueueMessages: ptr(int64(1)), OverflowPolicy: ptr(ish.EventsMailboxCreateRequestOverflowPolicyDropOldest)})
	if err != nil {
		t.Fatal(err)
	}
	defer m.Close()
	for i := 0; i < 2; i++ {
		if _, err := m.Send(ish.EventsMailboxSendRequest{Topic: ptr("t"), Payload: map[string]any{"n": i}}); err != nil {
			t.Fatal(err)
		}
	}
	stats, err := m.Stats()
	if err != nil || stats.Len != 1 {
		t.Fatalf("Stats = %+v, %v", stats, err)
	}
	if gaps, err := m.DrainDeliveryGaps(); err != nil || len(gaps) != 1 {
		t.Fatalf("DrainDeliveryGaps = %+v, %v", gaps, err)
	}
	if msg, err := m.Pop(); err != nil || msg == nil {
		t.Fatalf("Pop = %+v, %v", msg, err)
	}
	if msg, err := m.Pop(); err != nil || msg != nil {
		t.Fatalf("Pop on empty = %+v, %v", msg, err)
	}
	if tags, err := m.StaticTelemetryTags(ish.EventsMailboxTelemetryTagsRequest{MessageClass: "OrdinaryNotifications", Status: "sent"}); err != nil || tags.EventClass == "" {
		t.Fatalf("StaticTelemetryTags = %+v, %v", tags, err)
	}
}

func TestContextOffloaderPromptCacheAndRemoteAgentDefaults(t *testing.T) {
	c := open(t)
	dir := filepath.Join(t.TempDir(), "offload")
	path, err := ish.NewContextOffloader(c).Offload(ish.ContextOffloadOutputRequest{Output: strings.Repeat("x", 4096), MaxBytes: ptr(int64(16)), Directory: &dir})
	if err != nil || path == nil {
		t.Fatalf("Offload = %v, %v", path, err)
	}
	if small, err := ish.NewContextOffloader(c).Offload(ish.ContextOffloadOutputRequest{Output: "tiny", MaxBytes: ptr(int64(1024)), Directory: &dir}); err != nil || small != nil {
		t.Fatalf("Offload(small) = %v, %v", small, err)
	}
	block, err := ish.NewPromptCache(c).MarkPromptCacheable(ish.ModelCacheableTextRequest{Content: "hello"})
	if err != nil || block.Text != "hello" || block.CacheControl.Type == "" {
		t.Fatalf("MarkPromptCacheable = %+v, %v", block, err)
	}
	r := ish.NewRemoteAgent(c, "http://127.0.0.1:1", ptr("k"), ptr(0.5))
	if r.Url() != "http://127.0.0.1:1" || *r.ApiKey() != "k" || *r.Timeout() != 0.5 {
		t.Fatalf("RemoteAgent fields %q %v %v", r.Url(), r.ApiKey(), r.Timeout())
	}
	if _, err := r.Run(ish.RemoteAgentRunRequest{Prompt: "hi"}); err == nil {
		t.Fatal("an unreachable remote agent must fail in Rust")
	}
}
