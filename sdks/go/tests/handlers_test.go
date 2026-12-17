package tests

import (
	"encoding/json"
	"runtime"
	"sync/atomic"
	"testing"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/internal/native"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func decode[T any](value any) (T, error) {
	var out T
	raw, err := json.Marshal(value)
	if err == nil {
		err = json.Unmarshal(raw, &out)
	}
	return out, err
}

// fanOut is a workflow graph of one fan-out node over the items 0..n-1 (handler "probe"), or two steps of the handler "probe" in a row.
func fanOut(items int) (ish.WorkflowGraphRunRequest, error) {
	list := make([]any, items)
	for i := range list {
		list[i] = i
	}
	return decode[ish.WorkflowGraphRunRequest](map[string]any{"workflow_id": "w", "initial_state": map[string]any{"items": list},
		"graph": map[string]any{"entry": "probe", "max_steps": 100, "edges": map[string]any{"probe": []any{"END"}},
			"nodes": []any{map[string]any{"id": "probe", "kind": "map_fan_out", "handler": "probe", "items_path": "items", "output_key": "out", "max_concurrency": items}}}})
}

func twoSteps() (ish.WorkflowGraphRunRequest, error) {
	return decode[ish.WorkflowGraphRunRequest](map[string]any{"workflow_id": "w", "initial_state": map[string]any{},
		"graph": map[string]any{"entry": "a", "max_steps": 100, "edges": map[string]any{"a": []any{"b"}, "b": []any{"END"}},
			"nodes": []any{map[string]any{"id": "a", "kind": "step", "handler": "probe"}, map[string]any{"id": "b", "kind": "step", "handler": "probe"}}}})
}

func workflowOf(t *testing.T, client ish.IshClient) *ish.DurableWorkflow {
	t.Helper()
	created, err := client.PersistenceCreate(ish.PersistenceCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	return ish.DurableWorkflow{}.Borrow(client, *created.Handle, ish.DurableWorkflowOptions{})
}

func peakOf(t *testing.T, async bool) int64 {
	t.Helper()
	var running, peak atomic.Int64
	handler := ish.ToolHandler{}.Blocking(func(_ string, arguments any, _ *ish.Cancellation) (any, error) {
		now := running.Add(1)
		for seen := peak.Load(); now > seen && !peak.CompareAndSwap(seen, now); seen = peak.Load() {
		}
		time.Sleep(60 * time.Millisecond)
		running.Add(-1)
		return arguments, nil
	})
	request, err := fanOut(4)
	if err != nil {
		t.Fatal(err)
	}
	workflow := workflowOf(t, open(t))
	handlers := map[string]ish.ToolHandler{"probe": handler}
	if async {
		_, err = workflow.RunGraphAsync(request, handlers, nil, nil).Wait()
	} else {
		_, err = workflow.RunGraph(request, handlers, nil, nil)
	}
	if err != nil {
		t.Fatal(err)
	}
	return peak.Load()
}

func TestABlockingCallNeverOverlapsHandlersAndAnAsyncCallDoes(t *testing.T) {
	if peak := peakOf(t, false); peak != 1 {
		t.Fatalf("blocking peak = %d", peak)
	}
	if peak := peakOf(t, true); peak < 2 {
		t.Fatalf("async peak = %d", peak)
	}
}

func TestAHandlerRegisteredAsAsyncIsRefusedBeforeItRunsInABlockingCall(t *testing.T) {
	var invoked atomic.Bool
	handler := ish.ToolHandler{}.Asynchronous(func(_ string, _ any, _ *ish.Cancellation) func() (any, error) {
		invoked.Store(true)
		return func() (any, error) { return nil, nil }
	})
	request, _ := twoSteps()
	workflow := workflowOf(t, open(t))
	handlers := map[string]ish.ToolHandler{"probe": handler}
	_, err := workflow.RunGraph(request, handlers, nil, nil)
	if code := codeOf(t, err); code != "async_handler_in_sync_call" || invoked.Load() {
		t.Fatalf("blocking call: code %s invoked %v", code, invoked.Load())
	}
	if _, err := workflowOf(t, open(t)).RunGraphAsync(request, handlers, nil, nil).Wait(); err != nil || !invoked.Load() {
		t.Fatalf("async call: %v invoked %v", err, invoked.Load())
	}
}

func TestABlockingHandlerThatReturnsAFutureIsRefused(t *testing.T) {
	client := open(t)
	handler := ish.ToolHandler{}.Blocking(func(_ string, _ any, _ *ish.Cancellation) (any, error) {
		return client.PersistenceCreateAsync(ish.PersistenceCreateRequest{}), nil
	})
	request, _ := twoSteps()
	_, err := workflowOf(t, client).RunGraph(request, map[string]ish.ToolHandler{"probe": handler}, nil, nil)
	if code := codeOf(t, err); code != "async_handler_in_sync_call" {
		t.Fatalf("code %s", code)
	}
}

// A handler's Cancellation reads Rust's state: a cancel of the call's Cancellation made inside the handler is seen at once by polling.
func TestAHandlerPollsRustsCancelStateAndAnUncancelledCallSeesNone(t *testing.T) {
	for _, cancelled := range []bool{true, false} {
		call := ish.NewCancellation()
		var saw atomic.Bool
		handler := ish.ToolHandler{}.Blocking(func(_ string, _ any, handlerCancellation *ish.Cancellation) (any, error) {
			if cancelled {
				call.Cancel()
				for deadline := time.Now().Add(5 * time.Second); time.Now().Before(deadline) && !handlerCancellation.IsCancelled(); time.Sleep(time.Millisecond) {
				}
			}
			if handlerCancellation.IsCancelled() {
				saw.Store(true)
			}
			return nil, nil
		})
		request, _ := twoSteps()
		_, err := workflowOf(t, open(t)).RunGraph(request, map[string]ish.ToolHandler{"probe": handler}, nil, call)
		if cancelled != saw.Load() {
			t.Fatalf("cancelled=%v but the handler saw %v", cancelled, saw.Load())
		}
		if cancelled && codeOf(t, err) != "stream_cancelled" {
			t.Fatalf("code %v", err)
		}
		if !cancelled && err != nil {
			t.Fatal(err)
		}
	}
}

// A Cancellation owns one Rust token, released when it is collected.
func TestACancellationsRustTokenIsReleasedWhenItIsCollected(t *testing.T) {
	open(t)
	baseline := native.Loaded().TokenLiveCount()
	for range 20 {
		ish.NewCancellation().Cancel()
	}
	if native.Loaded().TokenLiveCount() < baseline+1 {
		t.Fatal("a cancelled Cancellation holds no Rust token")
	}
	for range 200 {
		runtime.GC()
		if native.Loaded().TokenLiveCount() <= baseline {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("live tokens %d, baseline %d", native.Loaded().TokenLiveCount(), baseline)
}
