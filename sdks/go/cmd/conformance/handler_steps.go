package main

// handler_steps.go implements the operation_sequence steps of the handler-concurrency, handler-cancellation, async-handler,
// host-task-cancellation and token-release cases (test-harness code on the typed public SDK, no SDK behaviour).

import (
	"context"
	"fmt"
	"sync"
	"sync/atomic"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/internal/native"
	ish "github.com/ish-harness/ish-harness/sdks/go/ish"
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

// graphRun runs a workflow graph over a fresh in-memory store with the given host handlers, through the blocking or the async form.
func graphRun(client *IshClient, workflowID string, graph, state map[string]any, handlers map[string]ish.ToolHandler, async bool, cancellation *ish.Cancellation) (ish.WorkflowGraphRunResponse, error) {
	handle := asString(a_get(a_call(client.c, "persistence.create", map[string]any{"mode": "Memory"}), "data", "handle"))
	defer a_call(client.c, "handle.close", map[string]any{"handle": handle})
	workflow := ish.DurableWorkflow{}.Borrow(client.c, handle, ish.DurableWorkflowOptions{})
	request, err := viaJSON[ish.WorkflowGraphRunRequest](map[string]any{"workflow_id": workflowID, "initial_state": state, "graph": graph})
	if err != nil {
		return ish.WorkflowGraphRunResponse{}, err
	}
	if async {
		return workflow.RunGraphAsync(request, handlers, nil, cancellation).Wait()
	}
	return workflow.RunGraph(request, handlers, nil, cancellation)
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

func (p *overlapProbe) handler() ish.ToolHandler {
	return ish.ToolHandler{}.Blocking(func(_ string, arguments any, _ *ish.Cancellation) (any, error) {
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
	})
}

// handlerOverlap: handlers of a blocking call, an async call and an async fleet, and the most that ran at once.
func handlerOverlap(client *IshClient, spec map[string]any) (map[string]any, error) {
	items := int(asInt(spec["items"]))
	probe := &overlapProbe{}
	switch asString(spec["call"]) {
	case "fleet":
		request, err := viaJSON[ish.AsyncJobsOpenFleetRequest](map[string]any{"max_concurrency": asInt(spec["max_concurrency"])})
		if err != nil {
			return nil, err
		}
		fleet, err := client.c.OpenAsyncFleet(request, map[string]ish.ToolHandler{"worker": probe.handler()})
		if err != nil {
			return nil, err
		}
		defer fleet.Close()
		for i := 0; i < items; i++ {
			if _, err := fleet.Launch(ish.AsyncFleetLaunchRequest{SubagentName: ref("worker"), Prompt: ref(fmt.Sprintf("p%d", i))}); err != nil {
				return nil, err
			}
		}
		if _, err := fleet.Drain(ish.AsyncFleetDrainRequest{TimeoutSeconds: ref(30.0)}); err != nil {
			return nil, err
		}
		var bound any
		if reported := fleet.Opened().MaxConcurrency; reported != nil {
			bound = *reported
		}
		return map[string]any{"served": probe.served.Load(), "peak": probe.peak.Load(), "reported_bound": bound}, nil
	default:
		if _, err := graphRun(client, "overlap_"+asString(spec["call"]), nodeGraph("probe", items), itemsState(items), map[string]ish.ToolHandler{"probe": probe.handler()}, asString(spec["call"]) == "async", nil); err != nil {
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
	handler := ish.ToolHandler{}.Blocking(func(_ string, _ any, cancellation *ish.Cancellation) (any, error) {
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
	response, err := graphRun(client, "cancel_poll", twoStepGraph("poll", "after"), map[string]any{}, map[string]ish.ToolHandler{"poll": handler, "after": ish.ToolHandler{}.Blocking(func(string, any, *ish.Cancellation) (any, error) { return map[string]any{"ok": 1}, nil })}, asString(spec["call"]) == "async", outer)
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
	var handler ish.ToolHandler
	if asString(spec["handler"]) == "registered_async" {
		handler = ish.ToolHandler{}.Asynchronous(func(_ string, _ any, _ *ish.Cancellation) func() (any, error) {
			invoked.Store(true)
			return func() (any, error) { return nil, nil }
		})
	} else {
		handler = ish.ToolHandler{}.Blocking(func(_ string, _ any, _ *ish.Cancellation) (any, error) {
			invoked.Store(true)
			return &ish.Future[struct{}]{}, nil
		})
	}
	_, err := graphRun(client, "async_refusal", nodeGraph("later", 0), itemsState(0), map[string]ish.ToolHandler{"later": handler}, false, nil)
	return map[string]any{"code": errorCode(err), "invoked": invoked.Load()}, nil
}

// hostTaskCancel: Go cancels an in-flight call through the Cancellation it passed (no host task of its own); the running handler sees Rust's cancel.
func hostTaskCancel(client *IshClient, _ map[string]any) (map[string]any, error) {
	call := ish.NewCancellation()
	started, finished := make(chan struct{}), make(chan struct{})
	var saw atomic.Bool
	handler := ish.ToolHandler{}.Blocking(func(_ string, _ any, cancellation *ish.Cancellation) (any, error) {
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
		_, _ = graphRun(client, "host_task", nodeGraph("wait", 0), itemsState(0), map[string]ish.ToolHandler{"wait": handler}, true, call)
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
func tokenRelease(client *IshClient, spec map[string]any) (map[string]any, error) {
	scenario := asString(spec["scenario"])
	owner := client
	if scenario == "close_error" {
		fresh, err := newClient()
		if err != nil {
			return nil, err
		}
		owner = fresh
		defer fresh.Close()
	}
	baseline := liveTokens()
	model := mapModel(func(context.Context, map[string]any) (map[string]any, error) {
		if scenario == "error" {
			return nil, ish.NewError("model failed", nil, nil, nil)
		}
		return map[string]any{"content": "done"}, nil
	})
	handlers := ish.AgentHandlers{Model: model}
	typed, err := a_agentRequest(map[string]any{"user_prompt": "go"})
	if err != nil {
		return nil, err
	}
	stream, err := owner.c.AgentStream(typed, handlers, nil)
	if err != nil {
		return nil, err
	}
	switch scenario {
	case "result":
		_, _ = stream.Result()
	case "close_error":
		if err := owner.c.Close(); err != nil {
			return nil, err
		}
		first := stream.Close()
		answer := map[string]any{"close_code": errorCode(first), "second_close_ok": stream.Close() == nil}
		answer["released"] = settledTokens(baseline) <= baseline
		return answer, nil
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
