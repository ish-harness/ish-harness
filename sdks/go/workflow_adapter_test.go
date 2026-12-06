package ish

import (
	"context"
	"errors"
	"sync"
	"testing"
	"time"
)

type testWorkflowAdapter struct {
	mu   sync.Mutex
	rows map[string]map[string]any
}

func (a *testWorkflowAdapter) key(req map[string]any) string {
	return req["workflow_id"].(string) + "/" + req["step_name"].(string) + "/" + req["step_key"].(string)
}
func (a *testWorkflowAdapter) GetStepResult(req map[string]any) (map[string]any, error) {
	a.mu.Lock()
	defer a.mu.Unlock()
	return a.rows[a.key(req)], nil
}
func (a *testWorkflowAdapter) ClaimWorkflowStep(req map[string]any) (bool, error) {
	a.mu.Lock()
	defer a.mu.Unlock()
	key := a.key(req)
	if _, exists := a.rows[key]; exists {
		return false, nil
	}
	a.rows[key] = map[string]any{"snapshot_id": req["snapshot_id"], "status": "running", "input": req["input_payload"]}
	return true, nil
}
func (a *testWorkflowAdapter) SaveStepResult(req map[string]any) error {
	a.mu.Lock()
	defer a.mu.Unlock()
	a.rows[a.key(req)] = map[string]any{"snapshot_id": req["snapshot_id"], "status": req["status"], "input": req["input_payload"], "output": req["output_payload"]}
	return nil
}

func TestWorkflowAdapterUsesRustStepStateMachine(t *testing.T) {
	client := testClient(t)
	adapter := &testWorkflowAdapter{rows: map[string]map[string]any{}}
	store, err := NewWorkflowAdapterPersistenceStore(client, adapter)
	if err != nil {
		t.Fatal(err)
	}
	wf, err := NewDurableWorkflowWithStore(client, "go-adapter", store)
	if err != nil {
		t.Fatal(err)
	}
	executions := 0
	run := func(context.Context, any) (any, error) { executions++; return map[string]any{"answer": 42}, nil }
	opts := HostDurableStepOptions{StepKey: "fixed"}
	first, err := wf.RunHostStep(context.Background(), "work", map[string]any{"value": 1}, run, opts)
	if err != nil {
		t.Fatal(err)
	}
	second, err := wf.RunHostStep(context.Background(), "work", map[string]any{"value": 1}, run, opts)
	if err != nil {
		t.Fatal(err)
	}
	firstResult := first.(map[string]any)
	secondResult := second.(map[string]any)
	firstOutput := firstResult["output"].(map[string]any)
	secondOutput := secondResult["output"].(map[string]any)
	if executions != 1 || firstOutput["answer"] != secondOutput["answer"] {
		t.Fatalf("expected one execution and replay, got executions=%d first=%v second=%v", executions, first, second)
	}
	if err := store.Close(); err != nil {
		t.Fatal(err)
	}
}

func TestWorkflowHostStepCancellationInterruptsRetryDelayAndPersistsFailure(t *testing.T) {
	client := testClient(t)
	adapter := &testWorkflowAdapter{rows: map[string]map[string]any{}}
	store, err := NewWorkflowAdapterPersistenceStore(client, adapter)
	if err != nil {
		t.Fatal(err)
	}
	wf, err := NewDurableWorkflowWithStore(client, "go-cancel-retry", store)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	executions := 0
	started := time.Now()
	_, err = wf.RunHostStep(ctx, "work", map[string]any{"value": 1}, func(context.Context, any) (any, error) {
		executions++
		cancel()
		return nil, errors.New("transient callback failure")
	}, HostDurableStepOptions{
		StepKey:           "cancel-retry",
		Retries:           3,
		BackoffSeconds:    10,
		BackoffSecondsSet: true,
	})
	if err == nil {
		t.Fatal("expected Rust callback-step runner to report the cancelled failed attempt")
	}
	if elapsed := time.Since(started); elapsed > time.Second {
		t.Fatalf("retry delay ignored cancellation for %s", elapsed)
	}
	if executions != 1 {
		t.Fatalf("callback ran %d times after cancellation", executions)
	}
	row := adapter.rows["go-cancel-retry/work/cancel-retry"]
	if row == nil || row["status"] != "uncertain" {
		t.Fatalf("cancellation did not persist the uncertain claim state: %#v", row)
	}
	_ = store.Close()
}
