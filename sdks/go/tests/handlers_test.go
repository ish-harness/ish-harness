package tests

import (
	"reflect"
	"runtime"
	"sync/atomic"
	"testing"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/internal/native"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

type node func(map[string]any, *ish.Cancellation) (any, error)

// Graph.AddNode cannot be used here: the generated method sends `registered_handlers` with `workflow.graph.add_node`, which Rust's
// add_node refuses as an unknown node member. The graph is built through the internal layer with the same operations instead, and run on
// a public Workflow's handle through the completion entry point the generated Workflow.RunGraph uses, under the same session rules.

// graphOf creates a graph (`workflow.graph.create`) with the nodes and edges.
func graphOf(t *testing.T, entry string, nodes []map[string]any, edges [][2]string) string {
	t.Helper()
	raw, err := core.Call[core.Raw]("workflow.graph.create", map[string]any{"entry": entry, "max_steps": 100})
	if err != nil {
		t.Fatal(err)
	}
	// The handle is not a member of WorkflowGraphCreateResponse (the class fills it): it is read from the raw response, as Graph does.
	handle, err := core.HandleField(raw, "handle")
	if err != nil {
		t.Fatal(err)
	}
	for _, n := range nodes {
		n["handle"] = handle
		if _, err := core.Call[types.WorkflowGraphAddNodeResponse]("workflow.graph.add_node", n); err != nil {
			t.Fatal(err)
		}
	}
	for _, edge := range edges {
		if _, err := core.Call[types.WorkflowGraphAddEdgeResponse]("workflow.graph.add_edge", map[string]any{"handle": handle, "source": edge[0], "target": edge[1]}); err != nil {
			t.Fatal(err)
		}
	}
	t.Cleanup(func() { _, _ = core.Call[any]("handle.close", map[string]any{"handle": handle}) })
	return handle
}

// fanOut is a graph of one fan-out node over n items (handler "probe"), and its initial state holding the items.
func fanOut(t *testing.T, items int) (string, map[string]any) {
	t.Helper()
	list := make([]any, items)
	for i := range list {
		list[i] = map[string]any{"i": i}
	}
	graph := graphOf(t, "probe", []map[string]any{{"name": "probe", "kind": "map_fan_out", "items_path": "items", "output_key": "out", "max_concurrency": items}},
		[][2]string{{"probe", "END"}})
	return graph, map[string]any{"items": list}
}

// twoSteps is a graph of two steps of the handler "probe" in a row.
func twoSteps(t *testing.T) string {
	t.Helper()
	return graphOf(t, "a", []map[string]any{{"name": "a", "handler": "probe"}, {"name": "b", "handler": "probe"}}, [][2]string{{"a", "b"}, {"b", "END"}})
}

// runGraph runs the graph on a new public Workflow with the probe as the handler "probe": the async form when async is set.
func runGraph(t *testing.T, graph string, state any, probe node, cancellation *ish.Cancellation, async bool) (types.WorkflowGraphRunResponse, error) {
	t.Helper()
	w, err := ish.NewWorkflow("w", ish.WorkflowOptions{})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = w.Close() })
	handle, err := core.HandleOf(w)
	if err != nil {
		t.Fatal(err)
	}
	payload := map[string]any{"handle": handle, "workflow_id": "w", "graph_handle": graph, "initial_state": state, "registered_handlers": []string{"probe"}}
	routes := map[string]core.Route{"probe": core.FunctionRoute(probe, false)}
	run := func() (types.WorkflowGraphRunResponse, error) {
		return core.RunEntryAs[types.WorkflowGraphRunResponse](cancellation, "ish_ffi_workflow_graph_run_completion", payload, nil, routes, async, 0)
	}
	if async {
		return core.Spawn(run).Wait()
	}
	return run()
}

func peakOf(t *testing.T, async bool) int64 {
	t.Helper()
	var running, peak atomic.Int64
	probe := func(arguments map[string]any, _ *ish.Cancellation) (any, error) {
		now := running.Add(1)
		for seen := peak.Load(); now > seen && !peak.CompareAndSwap(seen, now); seen = peak.Load() {
		}
		time.Sleep(60 * time.Millisecond)
		running.Add(-1)
		return arguments, nil
	}
	graph, state := fanOut(t, 4)
	if _, err := runGraph(t, graph, state, probe, nil, async); err != nil {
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

// A graph node function has no async form in 0.2.0; the function registered as asynchronous is a Tool with IsAsync, served by an agent run.
func TestAHandlerRegisteredAsAsyncIsRefusedBeforeItRunsInABlockingCall(t *testing.T) {
	var invoked atomic.Bool
	tool := echoTool(func(map[string]any) (any, error) {
		invoked.Store(true)
		return "echoed", nil
	})
	tool.IsAsync = true
	var calls atomic.Int64
	agent := ish.Agent{Tools: []ish.Tool{tool}, ModelHandler: hostModel(&calls), ToolErrors: new(types.ToolErrorPolicyRaise)}
	_, err := agent.Run("x")
	if code := codeOf(t, err); code != "async_handler_in_sync_call" || invoked.Load() {
		t.Fatalf("blocking call: code %s invoked %v", code, invoked.Load())
	}
	calls.Store(0)
	if _, err := agent.RunAsync("x").Wait(); err != nil || !invoked.Load() {
		t.Fatalf("async call: %v invoked %v", err, invoked.Load())
	}
}

func TestABlockingHandlerThatReturnsAFutureIsRefused(t *testing.T) {
	probe := func(map[string]any, *ish.Cancellation) (any, error) {
		return ish.Security.CheckDomainAsync("https://example.com", []string{"example.com"}), nil
	}
	_, err := runGraph(t, twoSteps(t), map[string]any{}, probe, nil, false)
	if code := codeOf(t, err); code != "async_handler_in_sync_call" {
		t.Fatalf("code %s", code)
	}
}

// The work of the returned future runs on after the refusal: it is told once, and its Cancellation works until it ends.
func TestAFutureRefusedInABlockingCallIsToldOfTheCancelOnce(t *testing.T) {
	var told atomic.Int64
	woke, seen := make(chan struct{}, 9), make(chan bool, 1)
	probe := func(_ map[string]any, cancellation *ish.Cancellation) (any, error) {
		cancellation.OnCancel(func() { told.Add(1); woke <- struct{}{} })
		return core.Spawn(func() (any, error) {
			select {
			case <-woke:
				seen <- cancellation.IsCancelled()
			case <-time.After(10 * time.Second):
				seen <- false
			}
			return nil, nil
		}), nil
	}
	_, err := runGraph(t, twoSteps(t), map[string]any{}, probe, nil, false)
	if code := codeOf(t, err); code != "async_handler_in_sync_call" {
		t.Fatalf("code %s", code)
	}
	if !<-seen || told.Load() != 1 {
		t.Fatalf("the running future was told %d times", told.Load())
	}
}

// The request's token is held while the refused future's work runs, and released once it ends: releasing a token id answers 0 while it is held.
func TestAFutureRefusedInABlockingCallKeepsItsCancellationUntilItEnds(t *testing.T) {
	refused := func() (uint64, func()) {
		var token uint64
		end, ended := make(chan struct{}), make(chan struct{})
		probe := func(_ map[string]any, cancellation *ish.Cancellation) (any, error) {
			cancellation.OnCancel(func() {})
			token = reflect.ValueOf(cancellation).Elem().FieldByName("token").Elem().FieldByName("id").Uint()
			return core.Spawn(func() (any, error) {
				defer close(ended)
				<-end
				return nil, nil
			}), nil
		}
		_, err := runGraph(t, twoSteps(t), map[string]any{}, probe, nil, false)
		if code := codeOf(t, err); code != "async_handler_in_sync_call" {
			t.Fatalf("code %s", code)
		}
		return token, func() { close(end); <-ended; time.Sleep(time.Second) }
	}
	running, end := refused()
	if native.Loaded().TokenRelease(running) != 0 {
		t.Fatal("the token was released while the work ran")
	}
	end()
	over, end := refused()
	end()
	if native.Loaded().TokenRelease(over) != 1 {
		t.Fatal("the token was not released once the work ended")
	}
}

// A handler's Cancellation reads Rust's state: a cancel of the call's Cancellation made inside the handler is seen at once by polling.
func TestAHandlerPollsRustsCancelStateAndAnUncancelledCallSeesNone(t *testing.T) {
	for _, cancelled := range []bool{true, false} {
		call := must(ish.NewCancellation())
		var saw atomic.Bool
		probe := func(_ map[string]any, handlerCancellation *ish.Cancellation) (any, error) {
			if cancelled {
				call.Cancel()
				for deadline := time.Now().Add(5 * time.Second); time.Now().Before(deadline) && !handlerCancellation.IsCancelled(); time.Sleep(time.Millisecond) {
				}
			}
			if handlerCancellation.IsCancelled() {
				saw.Store(true)
			}
			return nil, nil
		}
		_, err := runGraph(t, twoSteps(t), map[string]any{}, probe, call, false)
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
	load(t)
	baseline := native.Loaded().TokenLiveCount()
	for range 20 {
		must(ish.NewCancellation()).Cancel()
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
