package main

// handler_steps.go implements the operation_sequence steps of the handler-concurrency, handler-cancellation, async-handler,
// host-task-cancellation and token-release cases (test-harness code on the typed public SDK, no SDK behaviour).

import (
	"context"
	"fmt"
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
		"host_task_cancel": hostTaskCancel, "token_release": tokenRelease,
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
	workflow := &ish.Workflow{WorkflowID: workflowID, Mode: new(types.WalModeMemory)}
	defer workflow.Close()
	maxSteps, _ := asInt64(spec["max_steps"])
	graph := &ish.Graph{Entry: new(asString(spec["entry"])), MaxSteps: new(int(maxSteps))}
	defer graph.Close()
	anyAsync := false
	for _, n := range asSlice(spec["nodes"]) {
		node := asMap(n)
		options, err := viaJSON[types.WorkflowGraphAddNodeRequest](node)
		if err != nil {
			return zero, err
		}
		handler := handlers[deref(options.Handler)]
		anyAsync = anyAsync || handler.async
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
	options := types.WorkflowGraphRunRequest{WorkflowID: new(workflowID), Cancellation: cancellation}
	if !anyAsync {
		if async {
			return workflow.RunGraphWithAsync(graph, state, options).Wait()
		}
		return workflow.RunGraphWith(graph, state, options)
	}
	handle, err := workflow.WorkflowHandle()
	if err != nil {
		return zero, err
	}
	graphHandle, err := graph.GraphHandle()
	if err != nil {
		return zero, err
	}
	routes, names := map[string]core.Route{}, []string{}
	for name, handler := range handlers {
		routes[name] = core.FunctionRoute(handler.run, handler.async)
		names = append(names, name)
	}
	payload := map[string]any{"handle": handle, "workflow_id": workflowID, "initial_state": state, "graph_handle": graphHandle,
		"registered_handlers": names}
	return core.RunEntryAs[types.WorkflowGraphRunResponse](cancellation, "ish_ffi_workflow_graph_run_completion", payload, nil, routes, async, 0)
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
		fleet, handle, opened, err := openFleet(int(asInt(spec["max_concurrency"])), ish.Subagent{Name: new("worker"), Run: probe.serve})
		if err != nil {
			return nil, err
		}
		defer a_call("handle.close", map[string]any{"handle": handle})
		for i := 0; i < items; i++ {
			if _, err := fleet.Invoke("async_fleet.launch", map[string]any{"handle": handle, "subagent_name": "worker", "prompt": fmt.Sprintf("p%d", i)}); err != nil {
				return nil, err
			}
		}
		if _, err := fleet.Invoke("async_fleet.drain", map[string]any{"handle": handle, "timeout_seconds": 30.0}); err != nil {
			return nil, err
		}
		var bound any
		if reported := opened.MaxConcurrency; reported != nil {
			bound = *reported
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
	outer := ish.NewCancellation()
	var observed atomic.Bool
	finished := make(chan struct{})
	handler := blockingStep(func(_ map[string]any, cancellation *ish.Cancellation) (any, error) {
		defer close(finished)
		outer.Cancel()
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
		handler = blockingStep(func(map[string]any, *ish.Cancellation) (any, error) {
			invoked.Store(true)
			return &ish.Future[struct{}]{}, nil
		})
	}
	_, err := graphRun(client, "async_refusal", nodeGraph("later", 0), itemsState(0), map[string]graphHandler{"later": handler}, false, nil)
	return map[string]any{"code": errorCode(err), "invoked": invoked.Load()}, nil
}

// hostTaskCancel: Go cancels an in-flight call through the Cancellation it passed (no host task of its own); the running handler sees Rust's cancel.
func hostTaskCancel(client *IshClient, _ map[string]any) (map[string]any, error) {
	call := ish.NewCancellation()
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

// tokenRelease: a stream's end (last event, result or error) and a close that Rust refuses leave no native token behind.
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

// openFleet opens an async fleet whose subagents are the host functions (the generated Fleet's own open, through the
// internal layer: the public Fleet does not expose the open answer, whose max_concurrency the case reads). The
// returned client runs the async_fleet operations on its handle.
func openFleet(maxConcurrency int, subagents ...ish.Subagent) (*IshClient, string, types.AsyncJobsOpenFleetResponse, error) {
	var zero types.AsyncJobsOpenFleetResponse
	routes, names := map[string]core.Route{}, []string{}
	for _, item := range subagents {
		routes[deref(item.Name)] = core.FunctionRoute(item.Run, item.IsAsync)
		names = append(names, deref(item.Name))
	}
	payload, err := core.WithMembers(types.AsyncJobsOpenFleetRequest{MaxConcurrency: &maxConcurrency}, map[string]any{"subagents": names})
	if err != nil {
		return nil, "", zero, err
	}
	library, err := core.LoadedLibrary()
	if err != nil {
		return nil, "", zero, err
	}
	session := core.NewSession(nil, routes, nil, true, []string{"__ish_fleet_closed"})
	raw, err := core.OpenOn[core.Raw](library.AsyncJobsOpenFleet, payload, session)
	if err != nil {
		return nil, "", zero, err
	}
	handle, err := core.HandleField(raw, "handle")
	if err != nil {
		return nil, "", zero, err
	}
	opened, err := core.DecodeAs[types.AsyncJobsOpenFleetResponse](raw)
	if err != nil {
		return nil, "", zero, err
	}
	return &IshClient{}, handle, opened, nil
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
