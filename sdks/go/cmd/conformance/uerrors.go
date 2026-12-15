package main

// uerrors.go: the Go runner's probes of the error, streaming and cancellation contract (u-errors). Each returns the
// `<kind>_results` value of its case kind, through the generated SDK's public API only, with the same scripted host
// model and host tool as the Rust runner's probes (sdks/conformance/rust/src/uerrors.rs).

import (
	"context"
	"encoding/json"
	"math"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/native"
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
	if coded, ok := a_asCoded(err); ok && coded.Code() != "" {
		return coded.Code()
	}
	return nil
}

// errorTypeOfCode is the catalogue type of an envelope's code.
func errorTypeOfCode(code any) any {
	text, ok := code.(string)
	if !ok || text == "" {
		return "IshError"
	}
	return errorType(ish.NewError("", text, nil, nil))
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
			"parameters": map[string]any{"type": "object", "properties": map[string]any{"value": map[string]any{"type": "string"}}}}},
	}
}

// handlers are the probe's model and tool; request (a copy) loses its host tools to them.
func (p *uProbe) handlers(request map[string]any) (map[string]any, ish.AgentHandlers, error) {
	request = cloneMap(request)
	var handlers ish.AgentHandlers
	tool := ish.BlockingToolHandler(func(ctx context.Context, _ string, arguments any) (any, error) {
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
func (p *uProbe) runRaw(ctx context.Context, c ish.IshClient, request map[string]any) (any, error) {
	request, handlers, err := p.handlers(request)
	if err != nil {
		return nil, err
	}
	return a_runAgent(ctx, c, request, handlers, false)
}

// hostToolApproval: a host tool raises the SDK's ApprovalRequired error with details {reason: "needs sign-off"}.
func hostToolApproval(c ish.IshClient) any {
	probe := newUProbe(toolCallScript("ship"), func(context.Context, any) (string, error) {
		return "", ish.NewApprovalRequiredError("Approval required: needs sign-off",
			&ish.ApprovalRequiredDetails{Reason: ref("needs sign-off")})
	})
	data, err := probe.runRaw(context.Background(), c, toolRequest("ship"))
	coded, ok := a_asCoded(err)
	caused := ok && coded.Cause() != nil
	envelope := a_envelope(data, err)
	return map[string]any{
		"error_type":        errorTypeOfCode(envelope["code"]),
		"code":              envelope["code"],
		"message":           envelope["error"],
		"cause_is_original": caused,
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
func streamPull(c ish.IshClient) any {
	open := func(probe *uProbe) (*ish.AgentStream, error) {
		request, handlers, err := probe.handlers(toolRequest("lookup"))
		if err != nil {
			return nil, err
		}
		typed, err := a_agentRequest(request)
		if err != nil {
			return nil, err
		}
		return c.AgentStream(context.Background(), typed, handlers)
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
		eventTypes = append(eventTypes, event["event_type"])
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
	return map[string]any{
		"model_calls_before_first_pull": modelCallsBeforeFirstPull,
		"event_types":                   eventTypes,
		"early_stop": map[string]any{"events_seen": eventsSeen, "closed": closed,
			"next_after_close": errorCode(nextErr), "result_after_close": errorCode(resultErr)},
	}
}

// cancelCode: a host tool blocks until its own cancellation fires; the caller cancels mid-run.
func cancelCode(c ish.IshClient) any {
	var sawCancel, started atomic.Bool
	probe := newUProbe(toolCallScript("wait_for_cancel"), func(ctx context.Context, _ any) (string, error) {
		started.Store(true)
		for range 1000 {
			select {
			case <-ctx.Done():
				sawCancel.Store(true)
				return "", ish.NewError("operation cancelled", "stream_cancelled", nil, nil)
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
	envelope := a_envelope(probe.runRaw(ctx, c, toolRequest("wait_for_cancel")))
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
		runRaw(ctx, c, map[string]any{"user_prompt": "go"}))
	return map[string]any{
		"code":              envelope["code"],
		"error_type":        errorTypeOfCode(envelope["code"]),
		"tool_saw_cancel":   sawCancel.Load(),
		"precancelled_code": precancelled["code"],
	}
}

// hostFailureCodes: one host callback fails and the run ends with the catalogue code Rust decides from the failure: a
// coded error of a fatal tool code, a code the host reports from its model, a failing lifecycle hook or stream handler,
// and the failure texts Rust itself classifies (HandlerTimeout:, a missing status lookup).
func hostFailureCodes(c ish.IshClient) any {
	// result key, failing callback, code the host reports, failure message
	scenarios := [][4]string{
		{"ambiguity", "tool", "ambiguity", "host refused"},
		{"source_register_policy_error", "tool", "source_register_policy_error", "host refused"},
		{"trace_error", "model", "trace_error", "host refused"},
		{"lifecycle_hook_failed", "lifecycle", "", "host refused"},
		{"stream_handler_failed", "stream", "", "host refused"},
		{"handler_timeout", "lifecycle", "", "HandlerTimeout: host callback 'hook' did not complete within 5 ms"},
		{"status_lookup_not_provided", "lifecycle", "", "Status lookup required but not provided"},
	}
	results := map[string]any{}
	for _, scenario := range scenarios {
		name, via, code, message := scenario[0], scenario[1], scenario[2], scenario[3]
		failure := func() error { return ish.NewError(message, code, nil, nil) }
		probe := newUProbe(toolCallScript("lookup"), func(context.Context, any) (string, error) { return "", failure() })
		request, handlers, err := probe.handlers(toolRequest("lookup"))
		if err != nil {
			return map[string]any{"error": err.Error()}
		}
		switch via {
		case "model":
			handlers.Model = mapModel(func(context.Context, map[string]any) (map[string]any, error) { return nil, failure() })
		case "lifecycle":
			hook := ish.BlockingLifecycleHandler(func(context.Context, ish.LifecycleRequest) (any, error) { return nil, failure() })
			handlers.Lifecycle = &hook
		case "stream":
			consumer := ish.BlockingStreamHandler(func(context.Context, map[string]any) error { return failure() })
			handlers.Stream = &consumer
		}
		envelope := a_envelope(a_runAgent(context.Background(), c, request, handlers, false))
		results[name] = map[string]any{"code": envelope["code"], "error_type": errorTypeOfCode(envelope["code"])}
	}
	return results
}

// workflowPendingRaise: a durable step needing approval, by default and with raise_on_pending_approval.
func workflowPendingRaise(c ish.IshClient) any {
	handle := asString(a_get(a_call(c, "persistence.create", map[string]any{"mode": "Memory"}), "data", "handle"))
	workflow := ish.BorrowDurableWorkflow(c, handle, ish.DurableWorkflowOptions{})
	gate := ish.BlockingToolHandler(func(_ context.Context, _ string, input any) (any, error) { return input, nil })
	runSequence := func(workflowID string, raise bool) map[string]any {
		request, err := viaJSON[ish.WorkflowGraphRunRequest](map[string]any{
			"workflow_id": workflowID, "initial_state": map[string]any{"n": 0},
			"graph": map[string]any{"entry": "gate", "nodes": []any{map[string]any{"id": "gate", "kind": "step",
				"handler": "gate", "requires_approval": true}},
				"edges": map[string]any{"gate": []any{"END"}}},
			"raise_on_pending_approval": raise,
		})
		if err != nil {
			return a_envelope(nil, ish.NewError(err.Error(), "invalid_argument", nil, nil))
		}
		return a_envelope(workflow.RunGraph(context.Background(), request, map[string]ish.ToolHandler{}, &gate))
	}
	defaulted := runSequence("u_errors_pending_default", false)
	raised := runSequence("u_errors_pending_raise", true)
	a_call(c, "handle.close", map[string]any{"handle": handle})
	return map[string]any{
		"default_status": a_get(defaulted, "data", "status"),
		"raise": map[string]any{
			"code":       raised["code"],
			"error_type": errorTypeOfCode(raised["code"]),
			"message":    raised["error"],
		},
	}
}

// eventBusWait: a poll waiting on an empty subscription, cancelled mid-wait through the native cancellation token its
// `cancellation_token` member names (the typed request carries the raw token id).
func eventBusWait(c ish.IshClient) any {
	bus := asString(a_get(a_call(c, "events.create", nil), "data", "handle"))
	subscription := asString(a_get(a_call(c, "events.subscribe", map[string]any{"handle": bus}), "data", "subscription"))
	lib := native.Loaded()
	token := lib.TokenCreate()
	cancelled := make(chan struct{})
	go func() {
		defer close(cancelled)
		time.Sleep(100 * time.Millisecond)
		lib.TokenCancelID(token)
	}()
	id := int64(token)
	_, err := c.EventsPoll(ish.EventsPollRequest{Subscription: &subscription, WaitMs: ref(int64(10000)), CancellationToken: &id})
	<-cancelled
	lib.TokenRelease(token)
	_, _ = c.HandleClose(ish.HandleCloseRequest{Handle: &bus})
	return map[string]any{"code": errorCode(err)}
}

// jsonNumbers: an integer beyond 2^53 through an untyped field (an event payload), and a payload with a NaN (which the
// SDK sends to Rust as a bare NaN).
func jsonNumbers(c ish.IshClient) any {
	bus := asString(a_get(a_call(c, "events.create", nil), "data", "handle"))
	subscription := a_get(a_call(c, "events.subscribe", map[string]any{"handle": bus}), "data", "subscription")
	_, _ = c.EventsPublish(ish.EventsPublishRequest{Handle: ref(bus), Topic: ref("n"),
		Payload: map[string]any{"n": json.Number("9007199254740993")}})
	polled := a_call(c, "events.poll", map[string]any{"subscription": subscription})
	message := ""
	if messages := asSlice(a_get(polled, "data", "messages")); len(messages) > 0 {
		message = asString(messages[0])
	}
	exact := strings.Contains(message, "9007199254740993")
	_, nanErr := c.EventsPublish(ish.EventsPublishRequest{Handle: ref(bus), Topic: ref("n"),
		Payload: map[string]any{"n": math.NaN()}})
	nan := a_envelope(nil, nanErr)
	a_call(c, "handle.close", map[string]any{"handle": bus})
	return map[string]any{
		"big_integer_exact": exact,
		"nan":               map[string]any{"code": nan["code"], "message": nan["error"]},
	}
}

// uErrorResults runs the probe of a u-errors case kind (nil for every other kind).
func uErrorResults(client *IshClient, kind string) map[string]any {
	probes := map[string]func(ish.IshClient) any{
		"host_tool_approval": hostToolApproval, "stream_pull": streamPull, "cancel_code": cancelCode, "host_failure_codes": hostFailureCodes,
		"workflow_pending_raise": workflowPendingRaise, "event_bus_wait": eventBusWait, "json_numbers": jsonNumbers,
	}
	out := map[string]any{}
	for name := range probes {
		out[name+"_results"] = nil
	}
	if probe, ok := probes[kind]; ok {
		out[kind+"_results"] = probe(client.c)
	}
	return out
}
