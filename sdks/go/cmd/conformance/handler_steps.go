package main

// handler_steps.go implements the operation_sequence steps of the handler-concurrency, handler-cancellation, async-handler,
// host-task-cancellation and token-release cases (test-harness code on the typed public SDK, no SDK behaviour).

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"sync"
	"sync/atomic"
	"time"
	"unsafe"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/internal/native"
	ish "github.com/ish-harness/ish-harness/sdks/go/ish"
	iserrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// runHandlerStep runs the handler step the step map names; ok is false when it names none.
func runHandlerStep(client *IshClient, step map[string]any) (answer map[string]any, ok bool, err error) {
	steps := map[string]func(*IshClient, map[string]any) (map[string]any, error){
		"handler_overlap": handlerOverlap, "handler_cancel_poll": handlerCancelPoll, "async_handler_refusal": asyncHandlerRefusal,
		"host_task_cancel": hostTaskCancel, "token_release": tokenRelease, "lazy_close": lazyClose, "storage_directory": storageDirectory,
		"close_warnings":       closeWarnings,
		"after_the_end":        afterTheEnd,
		"failing_model_stream": failingModelStream,
		"typed_history":        typedHistory,
	}
	for key, run := range steps {
		if spec, named := step[key].(map[string]any); named {
			answer, err = run(client, spec)
			return answer, true, err
		}
	}
	return nil, false, nil
}

// graphHandler is a host step of a graph: its function, and whether the SDK runs it as an asynchronous function.
type graphHandler struct {
	run   func(map[string]any, *ish.Cancellation) (any, error)
	async bool
}

func blockingStep(run func(map[string]any, *ish.Cancellation) (any, error)) graphHandler {
	return graphHandler{run: run}
}

// graphRun runs a workflow graph over a fresh in-memory store with the given host handlers, through the blocking or the
// async form. The graph map ({entry, max_steps, edges, nodes}) is built as an ish.Graph; each node's handler is the
// host function of its name. A handler registered as asynchronous has no public form (Graph.AddNode takes a plain
// function), so a graph with one runs through the internal entry point with the same payload, its routes asynchronous.
func graphRun(_ *IshClient, workflowID string, spec, state map[string]any, handlers map[string]graphHandler, async bool, cancellation *ish.Cancellation) (types.WorkflowGraphRunResponse, error) {
	var zero types.WorkflowGraphRunResponse
	workflow, err := ish.NewWorkflow(workflowID, ish.WorkflowOptions{Mode: new(types.WalModeMemory)})
	if err != nil {
		return zero, err
	}
	defer workflow.Close()
	maxSteps, _ := asInt64(spec["max_steps"])
	graph, err := ish.NewGraph(ish.GraphOptions{Entry: new(asString(spec["entry"])), MaxSteps: new(int(maxSteps))})
	if err != nil {
		return zero, err
	}
	defer graph.Close()
	anyAsync := false
	for _, handler := range handlers {
		anyAsync = anyAsync || handler.async
	}
	for _, n := range asSlice(spec["nodes"]) {
		node := asMap(n)
		options, err := viaJSON[types.WorkflowGraphAddNodeRequest](node)
		if err != nil {
			return zero, err
		}
		if anyAsync {
			// Rust serves every node of such a run by the run's fallback handler: the nodes are added without a function of their own.
			graphHandle, err := core.HandleOf(graph)
			if err != nil {
				return zero, err
			}
			options.Name = asString(node["id"])
			if _, err := callOn[types.WorkflowGraphAddNodeResponse]("workflow.graph.add_node", graphHandle, options); err != nil {
				return zero, err
			}
			continue
		}
		handler := handlers[deref(options.Handler)]
		if _, err := graph.AddNodeWith(asString(node["id"]), handler.run, options); err != nil {
			return zero, err
		}
	}
	for source, targets := range asMap(spec["edges"]) {
		for _, target := range asSlice(targets) {
			if _, err := graph.AddEdge(source, asString(target)); err != nil {
				return zero, err
			}
		}
	}
	options := types.WorkflowGraphRunRequest{WorkflowID: workflowID, Cancellation: cancellation}
	if !anyAsync {
		if async {
			return workflow.RunGraphWithAsync(graph, state, options).Wait()
		}
		return workflow.RunGraphWith(graph, state, options)
	}
	handle, err := core.HandleOf(workflow)
	if err != nil {
		return zero, err
	}
	graphHandle, err := core.HandleOf(graph)
	if err != nil {
		return zero, err
	}
	// Rust lays the run's own members over the store's and serves every node by the run's fallback handler (so it lists no names).
	var fallback core.Route
	for _, handler := range handlers {
		fallback = core.FunctionRoute(handler.run, handler.async)
	}
	payload, err := core.Layer(nil, map[string]any{"graph_handle": graphHandle, "initial_state": state, "workflow_id": workflowID},
		map[string]any{"handle": handle, "workflow_id": workflowID})
	if err != nil {
		return zero, err
	}
	return core.RunEntryAs[types.WorkflowGraphRunResponse](cancellation, "ish_ffi_workflow_graph_run_completion", payload, fallback, map[string]core.Route{}, async, 0)
}

// itemsState is the initial state of a graph that fans out over `items` numbers.
func itemsState(items int) map[string]any {
	list := []any{}
	for i := 0; i < items; i++ {
		list = append(list, i)
	}
	return map[string]any{"items": list}
}

// nodeGraph is a graph of one map_fan_out node (or one plain step when items is 0) served by the handler.
func nodeGraph(handler string, items int) map[string]any {
	node := map[string]any{"id": "node", "kind": "step", "handler": handler}
	if items > 0 {
		node = map[string]any{"id": "node", "kind": "map_fan_out", "handler": handler, "items_path": "items", "output_key": "mapped", "max_concurrency": items}
	}
	return map[string]any{"entry": "node", "max_steps": 5, "edges": map[string]any{"node": []any{"END"}}, "nodes": []any{node}}
}

// overlapProbe is a host handler that sleeps 100 ms and records how many handlers ran at once.
type overlapProbe struct{ running, peak, served atomic.Int64 }

func (p *overlapProbe) handler() graphHandler {
	return blockingStep(p.serve)
}

func (p *overlapProbe) serve(arguments map[string]any, _ *ish.Cancellation) (any, error) {
	now := p.running.Add(1)
	for {
		seen := p.peak.Load()
		if now <= seen || p.peak.CompareAndSwap(seen, now) {
			break
		}
	}
	time.Sleep(100 * time.Millisecond)
	p.running.Add(-1)
	p.served.Add(1)
	return arguments, nil
}

// handlerOverlap: handlers of a blocking call, an async call and an async fleet, and the most that ran at once.
func handlerOverlap(client *IshClient, spec map[string]any) (map[string]any, error) {
	items := int(asInt(spec["items"]))
	probe := &overlapProbe{}
	switch asString(spec["call"]) {
	case "fleet":
		// Rust drives the fleet through the Fleet class (launch, drain_with, close): so does Go.
		var bound any
		fleetOptions := ish.FleetOptions{}
		if limit, ok := asInt64(spec["max_concurrency"]); ok {
			fleetOptions.MaxConcurrency = new(int(limit))
			bound = limit
		}
		fleet, err := ish.NewFleet([]ish.Subagent{{Name: "worker", Function: probe.serve}}, fleetOptions)
		if err != nil {
			return nil, err
		}
		defer fleet.Close()
		for i := 0; i < items; i++ {
			if _, err := fleet.Launch("worker", fmt.Sprintf("p%d", i)); err != nil {
				return nil, err
			}
		}
		if _, err := fleet.DrainWith(types.AsyncFleetDrainRequest{TimeoutSeconds: ref(30.0)}); err != nil {
			return nil, err
		}
		return map[string]any{"served": probe.served.Load(), "peak": probe.peak.Load(), "reported_bound": bound}, nil
	default:
		if _, err := graphRun(client, "overlap_"+asString(spec["call"]), nodeGraph("probe", items), itemsState(items), map[string]graphHandler{"probe": probe.handler()}, asString(spec["call"]) == "async", nil); err != nil {
			return nil, err
		}
		return map[string]any{"served": probe.served.Load(), "peak": probe.peak.Load(), "overlapped": probe.peak.Load() > 1}, nil
	}
}

// twoStepGraph is the step first followed by the step after: a cancel during the first ends the run before the second (Rust checks the token between steps).
func twoStepGraph(first, after string) map[string]any {
	return map[string]any{"entry": "first", "max_steps": 5, "edges": map[string]any{"first": []any{"second"}, "second": []any{"END"}},
		"nodes": []any{map[string]any{"id": "first", "kind": "step", "handler": first}, map[string]any{"id": "second", "kind": "step", "handler": after}}}
}

// handlerCancelPoll: the handler cancels the call's Cancellation, then polls its own Cancellation (at most five seconds) until it reads cancelled.
func handlerCancelPoll(client *IshClient, spec map[string]any) (map[string]any, error) {
	outer := must(ish.NewCancellation())
	var observed atomic.Bool
	finished := make(chan struct{})
	handler := blockingStep(func(_ map[string]any, cancellation *ish.Cancellation) (any, error) {
		defer close(finished)
		outer.Cancel()
		// The call ends at Rust's cancel, which may be before this function returns: poll late, so the read below has to wait for it.
		time.Sleep(200 * time.Millisecond)
		for deadline := time.Now().Add(5 * time.Second); time.Now().Before(deadline); time.Sleep(time.Millisecond) {
			if cancellation.IsCancelled() {
				observed.Store(true)
				break
			}
		}
		return nil, nil
	})
	response, err := graphRun(client, "cancel_poll", twoStepGraph("poll", "after"), map[string]any{}, map[string]graphHandler{"poll": handler, "after": blockingStep(func(map[string]any, *ish.Cancellation) (any, error) { return map[string]any{"ok": 1}, nil })}, asString(spec["call"]) == "async", outer)
	waitFor(finished)
	return map[string]any{"code": errorCode(err), "observed": observed.Load(), "status": a_json(response.Status)}, nil
}

func waitFor(done <-chan struct{}) {
	select {
	case <-done:
	case <-time.After(10 * time.Second):
	}
}

// asyncHandlerRefusal: a blocking call refuses a handler registered as asynchronous before it runs, and a blocking handler that returns an awaitable.
func asyncHandlerRefusal(client *IshClient, spec map[string]any) (map[string]any, error) {
	var invoked atomic.Bool
	var handler graphHandler
	if asString(spec["handler"]) == "registered_async" {
		handler = graphHandler{run: func(map[string]any, *ish.Cancellation) (any, error) {
			invoked.Store(true)
			return nil, nil
		}, async: true}
	} else {
		// Rust's types give a blocking handler no way to return a future: this case is also run through an asynchronously registered handler.
		handler = graphHandler{run: func(map[string]any, *ish.Cancellation) (any, error) {
			invoked.Store(true)
			return nil, nil
		}, async: true}
	}
	_, err := graphRun(client, "async_refusal", nodeGraph("later", 0), itemsState(0), map[string]graphHandler{"later": handler}, false, nil)
	return map[string]any{"code": errorCode(err), "invoked": invoked.Load()}, nil
}

// hostTaskCancel: Go cancels an in-flight call through the Cancellation it passed (no host task of its own); the running handler sees Rust's cancel.
func hostTaskCancel(client *IshClient, _ map[string]any) (map[string]any, error) {
	call := must(ish.NewCancellation())
	started, finished := make(chan struct{}), make(chan struct{})
	var saw atomic.Bool
	handler := blockingStep(func(_ map[string]any, cancellation *ish.Cancellation) (any, error) {
		defer close(finished)
		close(started)
		for deadline := time.Now().Add(5 * time.Second); time.Now().Before(deadline); time.Sleep(5 * time.Millisecond) {
			if cancellation.IsCancelled() {
				saw.Store(true)
				break
			}
		}
		return nil, nil
	})
	var wg sync.WaitGroup
	wg.Add(1)
	go func() {
		defer wg.Done()
		_, _ = graphRun(client, "host_task", nodeGraph("wait", 0), itemsState(0), map[string]graphHandler{"wait": handler}, true, call)
	}()
	waitFor(started)
	call.Cancel()
	wg.Wait()
	waitFor(finished)
	return map[string]any{"handler_saw_cancel": saw.Load()}, nil
}

func liveTokens() uint64 { return native.Loaded().TokenLiveCount() }

// settledTokens is the live token count once it stops falling to baseline (a request goroutine may still be ending).
func settledTokens(baseline uint64) uint64 {
	for range 400 {
		if liveTokens() <= baseline {
			break
		}
		time.Sleep(5 * time.Millisecond)
	}
	return liveTokens()
}

// afterTheEnd: what an object kept past its call, or past its close, answers.
func afterTheEnd(_ *IshClient, _ map[string]any) (map[string]any, error) {
	persistence, err := ish.NewPersistence(ish.PersistenceOptions{Mode: new(types.WalModeMemory)})
	if err != nil {
		return nil, err
	}
	defer persistence.Close()
	outer, err := ish.NewCancellation()
	if err != nil {
		return nil, err
	}
	var kept *ish.Cancellation
	keep := func(_ map[string]any, cancellation *ish.Cancellation) (any, error) {
		kept = cancellation
		return true, nil
	}
	_, err = (&ish.SideEffect{Persistence: persistence}).ExecuteWith("intent", "step", "keep", types.SideEffectCapabilityTierStableIdempotency, keep, types.TransactionalSideEffectRunRequest{Cancellation: outer})
	if err != nil {
		return nil, err
	}
	before := kept.IsCancelled()
	outer.Cancel()
	sandbox, err := ish.NewSandbox(ish.SandboxOptions{RootDir: new(os.Getenv("ISH_CONFORMANCE_STORAGE_DIR"))})
	if err != nil {
		return nil, err
	}
	if err := sandbox.Close(); err != nil {
		return nil, err
	}
	_, accessor := sandbox.GetRootDir()
	return map[string]any{"cancelled_before": before, "cancelled_after": kept.IsCancelled(), "accessor_code": errorCode(accessor)}, nil
}

// tokenRelease: a stream's end (last event, result or error) and a close that Rust refuses leave no native token behind.
// lazyClose: a closed class stays closed (its handle is never re-created), whatever calls it next; closing twice is fine.
func lazyClose(_ *IshClient, _ map[string]any) (map[string]any, error) {
	metrics, err := ish.NewMetrics()
	if err != nil {
		return nil, err
	}
	first := metrics.Close()
	_, use := metrics.Snapshot()
	second := metrics.Close()
	return map[string]any{"first_close_ok": first == nil, "use_code": errorCode(use), "second_close_ok": second == nil}, nil
}

// typedHistory: a run whose history, built from the SDK's own message type, holds a user message with its content never set.
func typedHistory(_ *IshClient, _ map[string]any) (map[string]any, error) {
	asked := false
	model := func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
		asked = true
		return types.ModelResponse{Content: new("answered")}, nil
	}
	code := any("none")
	history := []types.ChatMessage{{Role: "user"}}
	if _, err := (ish.Agent{ModelHandler: model}).RunWith("next", types.AgentRunRequest{History: history}); err != nil {
		code = errorCode(err)
	}
	return map[string]any{"code": code, "model_asked": asked}, nil
}

// failingModelStream: a streamed run whose model handler fails ends the event loop normally, and result() reports the failure.
func failingModelStream(_ *IshClient, _ map[string]any) (map[string]any, error) {
	model := func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
		return types.ModelResponse{}, errors.New("the model is down")
	}
	stream, err := ish.Agent{ModelHandler: model}.Stream("go")
	if err != nil {
		return nil, err
	}
	loopEnded, loopCode := true, any("none")
	var resultCode any
	for _, err := range stream.Events() {
		if err != nil {
			loopEnded, loopCode = false, errorCode(err)
		}
	}
	if _, err := stream.Result(); err != nil {
		resultCode = errorCode(err)
	}
	if err := stream.Close(); err != nil {
		return nil, err
	}
	return map[string]any{"loop_ended": loopEnded, "loop_code": loopCode, "result_code": resultCode}, nil
}

// closeWarnings: a sandbox that left nothing running holds no close warnings, before it is closed, after it, and after a second close.
func closeWarnings(_ *IshClient, _ map[string]any) (map[string]any, error) {
	directory := os.Getenv("ISH_CONFORMANCE_STORAGE_DIR")
	sandbox, err := ish.NewSandbox(ish.SandboxOptions{RootDir: &directory})
	if err != nil {
		return nil, err
	}
	none := func() (bool, error) {
		warnings, err := sandbox.CloseWarnings()
		return warnings == nil, err
	}
	answer := map[string]any{}
	for _, at := range []string{"before", "after", "closed_twice"} {
		empty, err := none()
		if err != nil {
			return nil, err
		}
		answer[at] = empty
		if at != "closed_twice" {
			if err := sandbox.Close(); err != nil {
				return nil, err
			}
		}
	}
	return answer, nil
}

// storageDirectory: a Context built over a storage directory answers it from StorageDirectory() right after construction, and one built
// without a storage directory answers none.
func storageDirectory(_ *IshClient, _ map[string]any) (map[string]any, error) {
	directory := os.Getenv("ISH_CONFORMANCE_STORAGE_DIR")
	withStorage, err := ish.NewContext(ish.ContextOptions{StorageDir: directory})
	if err != nil {
		return nil, err
	}
	defer withStorage.Close()
	withoutStorage, err := ish.NewContext(ish.ContextOptions{})
	if err != nil {
		return nil, err
	}
	defer withoutStorage.Close()
	found, err := withStorage.StorageDirectory()
	if err != nil {
		return nil, err
	}
	none, err := withoutStorage.StorageDirectory()
	if err != nil {
		return nil, err
	}
	// Rust answers the canonical path: absolute, and the directory it made carries the name asked for.
	return map[string]any{"directory": found != nil && filepath.IsAbs(*found) && filepath.Base(*found) == filepath.Base(directory), "no_directory": none == nil}, nil
}

func tokenRelease(_ *IshClient, spec map[string]any) (map[string]any, error) {
	scenario := asString(spec["scenario"])
	baseline := liveTokens()
	model := mapModel(func(context.Context, map[string]any) (map[string]any, error) {
		if scenario == "error" {
			return nil, iserrors.NewError("model failed", nil, nil, nil)
		}
		return map[string]any{"content": "done"}, nil
	})
	stream, err := ish.Agent{ModelHandler: model}.Stream("go")
	if err != nil {
		return nil, err
	}
	if scenario == "close_error" {
		// There is no client to close first: closing the stream's native handle in Rust (as the Java runner does) makes
		// Rust's close of the stream fail; the SDK's Close still releases the local handle and token.
		id, err := streamHandleID(stream)
		if err != nil {
			return nil, err
		}
		if err := c_close(nil, id); err != nil {
			return nil, err
		}
		var code any
		if closeErr := stream.Close(); closeErr != nil {
			code = errorCode(closeErr)
		}
		secondOK := stream.Close() == nil
		return map[string]any{"released": settledTokens(baseline) <= baseline, "close_code": code, "second_close_ok": secondOK}, nil
	}
	switch scenario {
	case "result":
		_, _ = stream.Result()
	default:
		for {
			event, err := stream.Next()
			if err != nil || event == nil {
				break
			}
		}
	}
	released := settledTokens(baseline) <= baseline
	_ = stream.Close()
	return map[string]any{"released": released}, nil
}

func asInt(v any) int64 {
	n, _ := asInt64(v)
	return n
}

// streamHandleID is the native handle of an open agent stream. The public AgentStream does not expose it; the close_error
// scenario needs it to close the stream in Rust behind the SDK object's back, so it is read from the stream's handle cell.
func streamHandleID(stream *ish.AgentStream) (string, error) {
	field := reflect.ValueOf(stream).Elem().FieldByName("stream")
	cell, ok := reflect.NewAt(field.Type(), unsafe.Pointer(field.UnsafeAddr())).Elem().Interface().(*core.HandleCell)
	if !ok || cell == nil {
		return "", fmt.Errorf("agent stream has no handle cell")
	}
	return cell.ID()
}
