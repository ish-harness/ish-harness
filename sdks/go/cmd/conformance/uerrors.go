package main

// uerrors.go: the Go runner's probes of the error, streaming and cancellation contract (u-errors). Each returns the
// `<kind>_results` value of its case kind, through the generated SDK's public API only, with the same scripted host
// model and host tool as the Rust runner's probes (sdks/conformance/rust/src/uerrors.rs).

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"math/big"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
	iserrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// errorType is the catalogue type of the SDK error (the error class without its Error suffix); IshError (the base
// error) for no code or an uncatalogued one.
func errorType(err error) any {
	if err == nil {
		return nil
	}
	coded, ok := a_asCoded(err)
	if !ok {
		return "IshError"
	}
	name := strings.TrimSuffix(coded.Type(), "Error")
	if name == "" {
		return "IshError"
	}
	return name
}

// errorCode is the code of the SDK error, nil for none.
func errorCode(err error) any {
	if coded, ok := a_asCoded(err); ok && coded.Code() != nil {
		return *coded.Code()
	}
	return nil
}

// errorTypeOfCode is the catalogue type of an envelope's code.
func errorTypeOfCode(code any) any {
	text, ok := code.(string)
	if !ok || text == "" {
		return "IshError"
	}
	return errorType(iserrors.NewError("", &text, nil, nil))
}

// uProbe is a scripted host model and one host tool (its arguments and its own cancellation in, the answer or the host
// error out).
type uProbe struct {
	mu         sync.Mutex
	script     []map[string]any
	modelCalls atomic.Int64
	tool       func(ctx context.Context, arguments any) (string, error)
}

func newUProbe(script []map[string]any, tool func(context.Context, any) (string, error)) *uProbe {
	return &uProbe{script: script, tool: tool}
}

func toolCallScript(tool string) []map[string]any {
	return []map[string]any{
		{"tool_calls": []any{map[string]any{"id": "call_1", "name": tool, "arguments": map[string]any{"value": "x"}}}},
		{"content": "done"},
	}
}

func toolRequest(tool string) map[string]any {
	return map[string]any{
		"user_prompt": "go",
		"tools": []any{map[string]any{"name": tool, "description": "probe tool",
			"schema": map[string]any{"type": "object", "properties": map[string]any{"value": map[string]any{"type": "string"}}}}},
	}
}

// handlers are the probe's model and tool; request (a copy) loses its host tools to them.
func (p *uProbe) handlers(request map[string]any) (map[string]any, a_handlers, error) {
	request = cloneMap(request)
	var handlers a_handlers
	tool := a_blocking(func(_ string, arguments map[string]any, cancellation *ish.Cancellation) (any, error) {
		ctx := contextOf(cancellation)
		answer, err := p.tool(ctx, arguments)
		if err != nil {
			return nil, err
		}
		return answer, nil
	})
	if err := a_hostPrimitives(request, &handlers, tool, tool); err != nil {
		return request, handlers, err
	}
	handlers.Model = mapModel(func(context.Context, map[string]any) (map[string]any, error) {
		p.modelCalls.Add(1)
		p.mu.Lock()
		defer p.mu.Unlock()
		if len(p.script) == 0 {
			return map[string]any{"content": "done"}, nil
		}
		next := p.script[0]
		p.script = p.script[1:]
		return next, nil
	})
	return request, handlers, nil
}

// runRaw runs request with the probe's model and tool; the SDK error of a failed run.
func (p *uProbe) runRaw(ctx context.Context, request map[string]any) (any, error) {
	request, handlers, err := p.handlers(request)
	if err != nil {
		return nil, err
	}
	return a_runAgent(ctx, request, handlers, false)
}

// approvalDetails are the typed details of a raised ApprovalRequired error as the probes compare them across SDKs.
func approvalDetails(err error) any {
	var approval *iserrors.ApprovalRequiredError
	if !errors.As(err, &approval) {
		return nil
	}
	details := approval.Details
	if details == nil {
		return nil
	}
	var action any
	if details.Action != nil {
		action = map[string]any{"name": details.Action.Name, "id": details.Action.ID, "arguments": plain(details.Action.Arguments)}
	}
	var spent any
	if details.Spent != nil {
		spent = map[string]any{"turns": details.Spent.Turns, "tool_calls": details.Spent.ToolCalls}
	}
	return map[string]any{"reason": details.Reason, "snapshot_id_present": details.SnapshotID != nil && *details.SnapshotID != "", "action": action, "spent": spent}
}

// hostToolApproval: a host tool raises the SDK's ApprovalRequired error with details {reason: "needs sign-off"}; the typed
// details of that error and of the error of a run paused by Rust's own approval gate decode alike.
func hostToolApproval() any {
	ship := func(context.Context, any) (string, error) {
		return "", iserrors.NewApprovalRequiredError("Approval required: needs sign-off",
			iserrors.ApprovalRequiredDetails{Reason: "needs sign-off"})
	}
	probe := newUProbe(toolCallScript("ship"), ship)
	data, err := probe.runRaw(context.Background(), toolRequest("ship"))
	coded, ok := a_asCoded(err)
	caused := ok && coded.Cause() != nil
	envelope := a_envelope(data, err)
	pausedRequest := toolRequest("ship")
	pausedRequest["tools"].([]any)[0].(map[string]any)["requires_approval"] = true
	_, paused := newUProbe(toolCallScript("ship"), ship).runRaw(context.Background(), pausedRequest)
	unreadable := func(context.Context, any) (string, error) {
		return "", iserrors.NewApprovalRequiredError("Approval required: needs sign-off", iserrors.ApprovalRequiredDetails{
			Reason: "needs sign-off", Spent: &types.RunSpent{Turns: 1, ToolCalls: 1, CostUsd: -1, CostEstimateComplete: true}})
	}
	// a resume claim settled as `failed` ends `uncertain`. The claim is of an earlier pause, held while this
	// run is made: Rust does not tie the two, so this shows the outcome a host may give, not one Rust chose
	store := a_call("persistence.create", map[string]any{"mode": "memory"})
	storeHandle := a_get(store, "data", "handle")
	a_call("persistence.snapshot.save", map[string]any{"handle": storeHandle, "snapshot_id": "snap_unreadable", "payload": map[string]any{
		"snapshot_id": "snap_unreadable", "trace_id": "tr_unreadable", "status": "pending_approval", "step_index": 0,
		"history_json": "[]", "pending_actions_json": `[{"id":"call_1","name":"ship","arguments":{}}]`}})
	session := a_get(a_call("approval.resume.session.begin", map[string]any{"persistence_handle": storeHandle, "snapshot_id": "snap_unreadable", "approved": true}), "data", "handle")
	refusing := newUProbe(toolCallScript("ship"), unreadable)
	refusedData, refusal := refusing.runRaw(context.Background(), toolRequest("ship")) // err stays the first run's
	refused := a_envelope(refusedData, refusal)
	settled := a_call("approval.resume.session.settle", map[string]any{"handle": session, "outcome": "failed"})
	claim := a_call("persistence.snapshot.get_resume_claim", map[string]any{"handle": storeHandle, "snapshot_id": "snap_unreadable"})
	a_call("handle.close", map[string]any{"handle": session})
	a_call("handle.close", map[string]any{"handle": storeHandle})
	return map[string]any{
		"unreadable_spent": map[string]any{"code": refused["code"], "names_member": strings.Contains(fmt.Sprint(refused["error"]), "`spent`"), "model_calls": refusing.modelCalls.Load(),
			"settled_status": a_get(settled, "data", "status"), "claim_status": a_get(claim, "data", "claim", "status")},
		"error_type":        errorTypeOfCode(envelope["code"]),
		"code":              envelope["code"],
		"message":           envelope["error"],
		"cause_is_original": caused,
		"typed_details":     map[string]any{"host_raised": approvalDetails(err), "runner_paused": approvalDetails(paused)},
	}
}

// toolErrorResults is the tool_errors raise-mode result from the run's error: original is false in every SDK (the
// caller gets the typed error, whose cause is the host error).
func toolErrorResults(raised error, original error) map[string]any {
	if raised == nil {
		return map[string]any{"raised": false, "original": false, "cause_is_original": false, "error_type": nil}
	}
	coded, ok := a_asCoded(raised)
	cause := ok && original != nil && coded.Cause() == original
	return map[string]any{"raised": true, "original": false, "cause_is_original": cause, "error_type": errorType(raised)}
}

// streamPull: a streamed run with one tool call starts at the first pull; an early stop closes the stream and the run
// ends without an error raised.
func streamPull() any {
	open := func(probe *uProbe) (*ish.AgentStream, error) {
		request, handlers, err := probe.handlers(toolRequest("lookup"))
		if err != nil {
			return nil, err
		}
		return a_openStream(context.Background(), request, handlers)
	}
	probe := newUProbe(toolCallScript("lookup"), func(context.Context, any) (string, error) { return "found", nil })
	stream, err := open(probe)
	if err != nil {
		return map[string]any{"error": "open the agent stream: " + err.Error()}
	}
	time.Sleep(100 * time.Millisecond)
	modelCallsBeforeFirstPull := probe.modelCalls.Load()
	eventTypes := []any{}
	for {
		event, err := stream.Next()
		if err != nil || event == nil {
			break
		}
		eventTypes = append(eventTypes, event.EventType)
	}
	eventsAfterEnd := 0 // a loop over an ended stream has nothing left
	for range stream.Events() {
		eventsAfterEnd++
	}
	_, _ = stream.Result()
	_ = stream.Close()

	// Early stop after the first event.
	probe = newUProbe(toolCallScript("lookup"), func(context.Context, any) (string, error) {
		time.Sleep(200 * time.Millisecond)
		return "slow", nil
	})
	stream, err = open(probe)
	if err != nil {
		return map[string]any{"error": "open the agent stream: " + err.Error()}
	}
	eventsSeen := 0
	if first, err := stream.Next(); err == nil && first != nil {
		eventsSeen = 1
	}
	closed := stream.Close() == nil
	_, nextErr := stream.Next()
	_, resultErr := stream.Result()
	var loopErr error
	for _, err := range stream.Events() {
		loopErr = err
	}
	// Opening does not start the run: a close before any pull never does; a Result() before any pull never does; the first pull does.
	lazyProbe := newUProbe(toolCallScript("lookup"), func(context.Context, any) (string, error) { return "found", nil })
	lazy, err := open(lazyProbe)
	if err != nil {
		return map[string]any{"error": "open the agent stream: " + err.Error()}
	}
	_ = lazy.Close()
	time.Sleep(200 * time.Millisecond)
	modelCallsAfterCloseBeforePull := lazyProbe.modelCalls.Load()
	lazyProbe = newUProbe(toolCallScript("lookup"), func(context.Context, any) (string, error) { return "found", nil })
	lazy, err = open(lazyProbe)
	if err != nil {
		return map[string]any{"error": "open the agent stream: " + err.Error()}
	}
	time.Sleep(100 * time.Millisecond)
	modelCallsBeforeResult := lazyProbe.modelCalls.Load()
	var resultBeforePull any = "unexpected"
	// Result() before the end is the error stream_not_finished (it never returns a value and does not start the run):
	// result_before_pull is that error's code.
	if _, err := lazy.Result(); err != nil {
		resultBeforePull = errorCode(err)
	}
	time.Sleep(200 * time.Millisecond)
	modelCallsAfterResultBeforePull := lazyProbe.modelCalls.Load()
	_, _ = lazy.Next()
	runStartedByPull := lazyProbe.modelCalls.Load() > 0
	_ = lazy.Close()
	return map[string]any{
		"model_calls_before_first_pull": modelCallsBeforeFirstPull,
		"lazy_start": map[string]any{"model_calls_after_close_before_pull": modelCallsAfterCloseBeforePull,
			"model_calls_before_result": modelCallsBeforeResult, "result_before_pull": resultBeforePull,
			"model_calls_after_result_before_pull": modelCallsAfterResultBeforePull, "run_started_by_pull": runStartedByPull},
		"event_types":      eventTypes,
		"events_after_end": eventsAfterEnd,
		"early_stop": map[string]any{"events_seen": eventsSeen, "closed": closed,
			"next_after_close": errorCode(nextErr), "result_after_close": errorCode(resultErr), "loop_after_close": errorCode(loopErr)},
	}
}

// cancelCode: a host tool blocks until its own cancellation fires; the caller cancels mid-run.
func cancelCode() any {
	var sawCancel, started atomic.Bool
	probe := newUProbe(toolCallScript("wait_for_cancel"), func(ctx context.Context, _ any) (string, error) {
		started.Store(true)
		for range 1000 {
			select {
			case <-ctx.Done():
				sawCancel.Store(true)
				return "", iserrors.NewError("operation cancelled", codeOf("stream_cancelled"), nil, nil)
			case <-time.After(10 * time.Millisecond):
			}
		}
		return "never cancelled", nil
	})
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	cancelled := make(chan struct{})
	go func() {
		defer close(cancelled)
		for range 1000 {
			if started.Load() {
				break
			}
			time.Sleep(5 * time.Millisecond)
		}
		cancel()
	}()
	envelope := a_envelope(probe.runRaw(ctx, toolRequest("wait_for_cancel")))
	<-cancelled
	// The tool's goroutine may still be finishing after the run returned.
	for range 200 {
		if sawCancel.Load() {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	// A context already cancelled when the call starts.
	precancelled := a_envelope(newUProbe(toolCallScript("x"), func(context.Context, any) (string, error) { return "x", nil }).
		runRaw(ctx, map[string]any{"user_prompt": "go"}))
	return map[string]any{
		"stop_reason":              asMap(envelope["data"])["stop_reason"],
		"tool_saw_cancel":          sawCancel.Load(),
		"precancelled_stop_reason": asMap(precancelled["data"])["stop_reason"],
	}
}

// queuedToolAfterCancel: a blocking run is cancelled while the first of two calls that change something runs; the second never starts.
func queuedToolAfterCancel() any {
	var mu sync.Mutex
	started := []any{}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	calls := []any{}
	for _, path := range []string{"a", "b"} {
		calls = append(calls, map[string]any{"id": "call_" + path, "name": "write", "arguments": map[string]any{"path": path}})
	}
	// Declared parallel, so Rust asks for both calls at once.
	request := map[string]any{"user_prompt": "go", "tools": []any{map[string]any{"name": "write", "description": "Write a file.", "parallel_safe": true,
		"schema": map[string]any{"type": "object", "properties": map[string]any{"path": map[string]any{"type": "string"}}}}}}
	envelope := a_envelope(newUProbe([]map[string]any{{"tool_calls": calls}, {"content": "done"}}, func(own context.Context, arguments any) (string, error) {
		mu.Lock()
		started = append(started, asMap(arguments)["path"])
		mu.Unlock()
		time.Sleep(300 * time.Millisecond) // the second call is asked for meanwhile
		cancel()
		select {
		case <-own.Done():
		case <-time.After(10 * time.Second):
		}
		return "written", nil
	}).runRaw(ctx, request))
	mu.Lock()
	defer mu.Unlock()
	data := asMap(envelope["data"])
	return map[string]any{"started": len(started), "stop_reason": data["stop_reason"], "tool_calls_count": data["tool_calls_count"]}
}

// toolTimeoutCode: a tool misses the deadline of its request (the case has the core give it one): the run that raises tool errors ends with
// handler_timeout, the model of the other one reads the error and goes on.
func toolTimeoutCode() any {
	outcome := func(toolErrors string) any {
		request := toolRequest("slow")
		request["tool_errors"] = toolErrors
		data, err := newUProbe(toolCallScript("slow"), func(context.Context, any) (string, error) {
			time.Sleep(3 * time.Second)
			return "late", nil
		}).runRaw(context.Background(), request)
		if err != nil {
			return map[string]any{"code": errorCode(err), "error_type": errorType(err), "content": nil}
		}
		return map[string]any{"code": nil, "error_type": nil, "content": asMap(data)["content"]}
	}
	return map[string]any{"raise": outcome("raise"), "report": outcome("report")}
}

// hostFailureCodes: one host callback fails and the run ends with the catalogue code Rust decides from the failure: a
// coded error of a fatal tool code, a code the host reports from its model, a failing lifecycle hook or stream handler,
// and the failure texts Rust itself classifies (HandlerTimeout:, a missing status lookup).
func hostFailureCodes() any {
	// result key, failing callback, code the host reports, failure message
	scenarios := [][4]string{
		{"ambiguity", "tool", "ambiguity", "host refused"},
		{"source_register_policy_error", "tool", "source_register_policy_error", "host refused"},
		{"trace_error", "model", "trace_error", "host refused"},
		{"lifecycle_hook_failed", "lifecycle", "", "host refused"},
		{"stream_handler_failed", "stream", "", "host refused"},
		{"handler_timeout", "lifecycle", "", "HandlerTimeout: host callback 'hook' did not complete within 5 ms"},
		{"status_lookup_not_provided", "lifecycle", "", "Status lookup required but not provided"},
		{"policy_callback", "policy", "ambiguity", "host refused"},
	}
	results := map[string]any{}
	for _, scenario := range scenarios {
		name, via, code, message := scenario[0], scenario[1], scenario[2], scenario[3]
		failure := func() error { return iserrors.NewError(message, codeOf(code), nil, nil) }
		probe := newUProbe(toolCallScript("lookup"), func(context.Context, any) (string, error) { return "", failure() })
		request, handlers, err := probe.handlers(toolRequest("lookup"))
		if err != nil {
			return map[string]any{"error": err.Error()}
		}
		switch via {
		case "model":
			handlers.Model = mapModel(func(context.Context, map[string]any) (map[string]any, error) { return nil, failure() })
		case "lifecycle":
			handlers.Lifecycle = func(types.LifecycleRequest) (any, error) { return nil, failure() }
		case "stream":
			handlers.OnEvent = func(types.StreamEvent) error { return failure() }
		case "policy": // the policy is asked about the tool call's literal argument before the tool runs
			request["sanitize_literal_arguments"] = true
			handlers.Policy = func(any) (any, error) { return nil, failure() }
		}
		envelope := a_envelope(a_runAgent(context.Background(), request, handlers, false))
		results[name] = map[string]any{"code": envelope["code"], "error_type": errorTypeOfCode(envelope["code"])}
	}
	// the host's model reports a code with details: the run's error is the SDK's type of that code, with typed details
	for code, details := range map[string]map[string]any{
		"auth_required": {"variables": []any{"OPENAI_API_KEY", "AZURE_AI_KEY"}},
		"interrupted":   {"stop_reason": "interrupted"},
		"job_not_ended": {"job_id": "job-7"},
	} {
		failure := func() error { return iserrors.NewError("host refused", codeOf(code), details, nil) }
		probe := newUProbe(toolCallScript("lookup"), func(context.Context, any) (string, error) { return "", failure() })
		request, handlers, err := probe.handlers(toolRequest("lookup"))
		if err != nil {
			return map[string]any{"error": err.Error()}
		}
		handlers.Model = mapModel(func(context.Context, map[string]any) (map[string]any, error) { return nil, failure() })
		data, raised := a_runAgent(context.Background(), request, handlers, false)
		envelope := a_envelope(data, raised)
		results[code] = map[string]any{
			"code": envelope["code"], "error_type": errorTypeOfCode(envelope["code"]), "typed_details": typedFailureDetails(raised),
		}
	}
	return results
}

// typedFailureDetails reads the documented member of an auth_required, interrupted or job_not_ended error from the typed
// details of its own Go type; nil for any other error.
func typedFailureDetails(err error) any {
	var auth *iserrors.AuthRequiredError
	var interrupted *iserrors.InterruptedError
	var job *iserrors.JobNotEndedError
	switch {
	case errors.As(err, &auth) && auth.Details != nil:
		return map[string]any{"variables": auth.Details.Variables}
	case errors.As(err, &interrupted) && interrupted.Details != nil && interrupted.Details.StopReason != nil:
		return map[string]any{"stop_reason": *interrupted.Details.StopReason}
	case errors.As(err, &job) && job.Details != nil:
		return map[string]any{"job_id": job.Details.JobID}
	}
	return nil
}

// workflowPendingRaise: a durable step needing approval, by default and with raise_on_pending_approval. Rust runs both
// over one in-memory store through the Workflow class, the gate step served by a host step: so does Go.
func workflowPendingRaise() any {
	created := a_call("persistence.create", map[string]any{"mode": "memory"})
	store := asString(a_get(created, "data", "handle"))
	runSequence := func(workflowID string, raise bool) map[string]any {
		request := map[string]any{
			"workflow_id": workflowID, "initial_state": map[string]any{"n": 0},
			"graph": map[string]any{"entry": "gate", "nodes": []any{map[string]any{"id": "gate", "kind": "step", "handler": "gate", "requires_approval": true}},
				"edges": map[string]any{"gate": []any{"END"}}},
			"raise_on_pending_approval": raise,
		}
		return a_envelope(wfRunGraph(store, request, wfHandlers{steps: func(_ string, input map[string]any, _ *ish.Cancellation) (any, error) { return input, nil }}, nil, false))
	}
	defaulted := runSequence("u_errors_pending_default", false)
	raised := runSequence("u_errors_pending_raise", true)
	a_call("handle.close", map[string]any{"handle": store})
	return map[string]any{
		"default_status": a_get(defaulted, "data", "status"),
		"raise": map[string]any{
			"code":       raised["code"],
			"error_type": errorTypeOfCode(raised["code"]),
			"message":    raised["error"],
		},
	}
}

// eventBusWait: a poll waiting on an empty subscription, cancelled mid-wait through the public Cancellation.
func eventBusWait() any {
	events, err := ish.NewEventBus(ish.EventBusOptions{})
	if err != nil {
		return map[string]any{"error": err.Error()}
	}
	bus, err := core.HandleOf(events)
	if err != nil {
		return map[string]any{"error": err.Error()}
	}
	subscription := asString(a_get(a_call("events.subscribe", map[string]any{"handle": bus, "pattern": "n"}), "data", "subscription"))
	cancellation := must(ish.NewCancellation())
	cancelled := make(chan struct{})
	go func() {
		defer close(cancelled)
		time.Sleep(100 * time.Millisecond)
		cancellation.Cancel()
	}()
	_, err = events.PollWith(subscription, types.EventsPollRequest{WaitMs: 10000, Cancellation: cancellation})
	<-cancelled
	_ = events.Close()
	a_call("handle.close", map[string]any{"handle": bus}) // Rust's runner closes the handle itself after the class over it is dropped
	return map[string]any{"code": errorCode(err)}
}

// cancellationWait: Cancellation.Wait(timeout) for each timeout of the case. Rust decides how long a wait lasts (a negative or non-finite
// timeout is its invalid_argument error, a huge one waits the longest wait); a timeout with `cancel_after` is cancelled that many seconds
// in, so a wait that would last days ends at once.
func cancellationWait(testCase map[string]any) any {
	results := map[string]any{}
	for _, entry := range asSlice(testCase["timeouts"]) {
		item := asMap(entry)
		var timeout *float64
		if seconds, ok := asFloat64(item["seconds"]); ok {
			timeout = &seconds
		} else if _, text := item["seconds"].(string); text {
			nan := math.NaN()
			timeout = &nan
		}
		cancellation := must(ish.NewCancellation())
		var timer *time.Timer
		if after, ok := asFloat64(item["cancel_after"]); ok {
			timer = time.AfterFunc(time.Duration(after*float64(time.Second)), func() { cancellation.Cancel() })
		}
		limit, _ := core.WaitLimit(timeout) // the wait Rust decided, never the elapsed wall-clock time
		cancelled, err := cancellation.Wait(timeout)
		label := asString(item["label"])
		if err != nil {
			refusal := a_envelope(nil, err)
			results[label] = map[string]any{"cancelled": nil, "waited": nil, "code": refusal["code"], "message": refusal["error"]}
		} else {
			results[label] = map[string]any{"cancelled": cancelled, "waited": limit > 0, "code": nil, "message": nil}
		}
		if timer != nil {
			timer.Stop()
		}
	}
	return results
}

// jsonNumbers: the case's numbers (integers of any size, a fraction) through untyped members, to Rust and back: as an event
// payload, and merged by Rust (agent.request.layer) into the request the typed response hands back. A payload with a NaN.
func jsonNumbers(testCase map[string]any) any {
	numbers := asMap(testCase["numbers"])
	integers := asMap(numbers["integers"])
	members := map[string]any{"fraction": numbers["fraction"]}
	for name, text := range integers {
		whole, _ := new(big.Int).SetString(asString(text), 10)
		members[name] = whole
	}
	// Rust drives the event bus of this case through the raw operations: so does Go.
	bus := a_get(a_call("events.create", map[string]any{}), "data", "handle")
	subscription := a_get(a_call("events.subscribe", map[string]any{"handle": bus, "pattern": "n"}), "data", "subscription")
	a_call("events.publish", map[string]any{"handle": bus, "topic": "n", "payload": members})
	polled := a_call("events.poll", map[string]any{"subscription": subscription})
	message := ""
	if messages := asSlice(a_get(polled, "data", "messages")); len(messages) > 0 {
		message = asString(messages[0])
	}
	exact := true
	for _, text := range integers {
		exact = exact && strings.Contains(message, asString(text))
	}
	layered, layerErr := core.Call[types.AgentRequestLayerResponse]("agent.request.layer", types.AgentRequestLayerRequest{Layers: []any{
		map[string]any{"numbers": members}, map[string]any{"other": true}}})
	roundTrip := map[string]any{}
	if layerErr == nil {
		for name, value := range asMap(asMap(layered.Request)["numbers"]) {
			switch whole := value.(type) {
			case int64:
				roundTrip[name] = strconv.FormatInt(whole, 10)
			case *big.Int:
				roundTrip[name] = whole.String()
			case json.Number:
				roundTrip[name] = whole.String()
			default:
				roundTrip[name] = value
			}
		}
	}
	typedRoundTrip := map[string]any{}
	for name, text := range asMap(numbers["typed_integers"]) {
		whole, _ := strconv.ParseInt(asString(text), 10, 64)
		resp, err := core.Call[types.RunnerOptionsValidateResponse]("runner.options.validate", types.RunnerOptionsValidateRequest{WorkerID: ref(int(whole))})
		if err == nil && resp.WorkerID != nil {
			typedRoundTrip[name] = strconv.FormatInt(int64(*resp.WorkerID), 10)
		}
	}
	// The typed request holds a NaN, which JSON cannot: it is handed to the call, not written as a payload first.
	_, refused := callOn[types.EventsPublishResponse]("events.publish", asString(bus), types.EventsPublishRequest{Topic: "n", Payload: map[string]any{"n": math.NaN()}})
	nan := a_envelope(nil, refused)
	a_call("handle.close", map[string]any{"handle": bus})
	return map[string]any{
		"big_integer_exact": exact,
		"round_trip":        roundTrip,
		"typed_round_trip":  typedRoundTrip,
		"nan":               map[string]any{"code": nan["code"], "message": nan["error"]},
	}
}

// wireContract: an A2A message the history could not decode is refused by Rust (every SDK then decodes the history the same),
// and an error prints as Rust's message, the same text in every SDK.
func wireContract() any {
	shim := &IshClient{}
	// A required member of a typed Go request is never absent (its zero value is sent), so the calls that probe an absent
	// member go to Rust as the raw JSON they are.
	attempt := func(op string, payload map[string]any, raw ...bool) (any, map[string]any) {
		var data any
		var err error
		if len(raw) > 0 && raw[0] {
			data, err = core.Call[any](op, payload)
		} else {
			data, err = shim.Invoke(op, payload)
		}
		if err == nil {
			return data, nil
		}
		out := map[string]any{"refused": true, "code": nil, "message": err.Error(), "printed": err.Error()}
		if coded, ok := a_asCoded(err); ok {
			out["message"] = coded.Message()
			if coded.Code() != nil {
				out["code"] = *coded.Code()
			}
		}
		return nil, out
	}
	notRefused := map[string]any{"refused": false, "code": nil, "message": nil, "printed": nil}
	orNotRefused := func(refusal map[string]any) map[string]any {
		if refusal == nil {
			return notRefused
		}
		return refusal
	}
	created, _ := attempt("a2a.create", map[string]any{})
	handle := asString(a_get(created, "handle"))
	made, _ := attempt("a2a.message.create", map[string]any{"handle": handle, "sender": "a", "recipient": "b", "action": "query", "payload": map[string]any{"x": 1}})
	message := asMap(a_get(made, "message"))
	without := func(member string) map[string]any {
		out := map[string]any{}
		for key, value := range message {
			if key != member {
				out[key] = value
			}
		}
		return out
	}
	appended, _ := attempt("a2a.message.append", map[string]any{"handle": handle, "message": message})
	_, noID := attempt("a2a.message.append", map[string]any{"handle": handle, "message": without("message_id")}, true)
	_, noTime := attempt("a2a.message.append", map[string]any{"handle": handle, "message": without("timestamp")}, true)
	_, noSender := attempt("a2a.message.append", map[string]any{"handle": handle, "message": without("sender")}, true)
	_, noRecipient := attempt("a2a.message.append", map[string]any{"handle": handle, "message": without("recipient")}, true)
	history, _ := attempt("a2a.history", map[string]any{"handle": handle})
	_, unknown := attempt("a2a.history", map[string]any{"handle": "no-such-handle"})
	_, _ = attempt("handle.close", map[string]any{"handle": handle})
	entries := asSlice(a_get(history, "messages"))
	idsAreText := true
	for _, entry := range entries {
		if id := asString(asMap(entry)["message_id"]); id == "" {
			idsAreText = false
		}
	}
	model := mapModel(func(_ context.Context, _ map[string]any) (map[string]any, error) {
		return map[string]any{"content": "done", "prompt_tokens": int64(5), "completion_tokens": int64(2), "reasoning_tokens": int64(3)}, nil
	})
	run, runErr := ish.Agent{ModelHandler: model}.Run("go")
	if runErr != nil {
		return map[string]any{"error": runErr.Error()}
	}
	paused := iserrors.NewApprovalRequiredError("Approval required: sign-off", iserrors.ApprovalRequiredDetails{Reason: "sign-off", Action: &types.ToolInvocation{Name: "ship", Arguments: map[string]any{"x": int64(1)}, ID: new("c1")}})
	action := paused.Details.Action
	approves, approvesErr := core.Call[types.ApprovalActionsValidateResponse]("approval.actions.validate", types.ApprovalActionsValidateRequest{ApprovedActions: []types.ToolInvocation{*action}})
	return map[string]any{
		"typed_run":            map[string]any{"reasoning_tokens": run.ReasoningTokens, "cost_estimate_complete": run.CostEstimateComplete, "verification_status": string(run.Verification.Status)},
		"approval_action":      map[string]any{"name": action.Name, "id": action.ID, "arguments": plain(action.Arguments), "approves": approvesErr == nil && approves.Valid},
		"appended":             a_get(appended, "appended"),
		"filled":               map[string]any{"without_message_id": noID == nil, "without_timestamp": noTime == nil},
		"refused":              map[string]any{"without_sender": orNotRefused(noSender), "without_recipient": orNotRefused(noRecipient)},
		"history_count":        len(entries),
		"history_ids_are_text": idsAreText,
		"unknown_handle":       orNotRefused(unknown),
	}
}

// uErrorResults runs the probe of a u-errors case kind (nil for every other kind).
func uErrorResults(client *IshClient, kind string, testCase map[string]any) map[string]any {
	probes := map[string]func() any{
		"host_tool_approval": hostToolApproval, "stream_pull": streamPull, "cancel_code": cancelCode, "queued_tool_after_cancel": queuedToolAfterCancel, "tool_timeout_code": toolTimeoutCode, "host_failure_codes": hostFailureCodes,
		"workflow_pending_raise": workflowPendingRaise, "event_bus_wait": eventBusWait, "json_numbers": func() any { return jsonNumbers(testCase) },
		"cancellation_wait": func() any { return cancellationWait(testCase) }, "wire_contract": wireContract,
	}
	out := map[string]any{}
	for name := range probes {
		out[name+"_results"] = nil
	}
	if probe, ok := probes[kind]; ok {
		out[kind+"_results"] = probe()
	}
	return out
}
