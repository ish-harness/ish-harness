package main

// uerrors.go: the Go runner's probes of the error, streaming and cancellation contract (u-errors). Each returns the
// `<kind>_results` value of its case kind, through the generated SDK's public API only, with the same scripted host
// model and host tool as the Rust runner's probes (sdks/conformance/rust/src/uerrors.rs).

import (
	"context"
	"encoding/json"
	"errors"
	"math"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/native"
)

// errorType is the catalogue type of the SDK error object (the typed error's name without "Error"), "IshError" for the
// base error.
func errorType(err error) any {
	if err == nil {
		return nil
	}
	// the failure report a host callback returning err sends to Rust names its typed error
	var report struct {
		Type string `json:"type"`
		Code string `json:"code"`
	}
	if json.Unmarshal([]byte(native.Report(err)), &report) != nil || report.Code == "" {
		return "IshError"
	}
	name := report.Type
	if name == "Error" {
		return "IshError"
	}
	return strings.TrimSuffix(name, "Error")
}

func errorCode(err error) any {
	var ishErr *ish.Error
	if errors.As(err, &ishErr) && ishErr.Code != "" {
		return ishErr.Code
	}
	return nil
}

// scriptedModel answers call 1 with a tool call of tool ({"value":"x"}) and every later call with "done".
func scriptedModel(tool string, calls *atomic.Int64) *ish.HostModelProvider {
	return mapModel(func(context.Context, map[string]any) (map[string]any, error) {
		if calls.Add(1) == 1 {
			return map[string]any{"tool_calls": []any{map[string]any{"id": "call_1", "name": tool, "arguments": map[string]any{"value": "x"}}}}, nil
		}
		return map[string]any{"content": "done"}, nil
	})
}

func probeRequest(tool string, execute ish.ToolFunc, calls *atomic.Int64) ish.AgentRequest {
	prompt, description := "go", "probe tool"
	return ish.AgentRequest{
		UserPrompt: &prompt,
		Tools: []ish.Tool{{Name: tool, Description: &description,
			Parameters: map[string]any{"type": "object", "properties": map[string]any{"value": map[string]any{"type": "string"}}},
			Execute:    execute}},
		ModelProvider: scriptedModel(tool, calls),
	}
}

// hostToolApproval: a host tool returns the SDK's ApprovalRequired error with details {reason: "needs sign-off"}.
func hostToolApproval(c *ish.Client) any {
	var thrown error
	var calls atomic.Int64
	_, err := c.Run(context.Background(), probeRequest("ship", func(context.Context, map[string]any) (any, error) {
		thrown = ish.NewApprovalRequiredError("Approval required: needs sign-off", map[string]any{"reason": "needs sign-off"}, nil)
		return nil, thrown
	}, &calls))
	var ishErr *ish.Error
	cause := errors.As(err, &ishErr) && thrown != nil && ishErr.Unwrap() == thrown
	message := any(nil)
	if err != nil {
		message = err.Error()
	}
	return map[string]any{"error_type": errorType(err), "code": errorCode(err), "message": message, "cause_is_original": cause}
}

// streamPull: a streamed run with one tool call starts at the first pull; an early stop closes the stream and the run
// ends without an error.
func streamPull(c *ish.Client) any {
	var calls atomic.Int64
	stream := c.Stream(context.Background(), probeRequest("lookup", func(context.Context, map[string]any) (any, error) {
		return "found", nil
	}, &calls))
	time.Sleep(100 * time.Millisecond)
	before := calls.Load()
	eventTypes := []any{}
	for stream.Next() {
		eventTypes = append(eventTypes, stream.Event().EventType)
	}
	var slowCalls atomic.Int64
	early := c.Stream(context.Background(), probeRequest("lookup", func(context.Context, map[string]any) (any, error) {
		time.Sleep(200 * time.Millisecond)
		return "slow", nil
	}, &slowCalls))
	seen := 0
	if early.Next() {
		seen = 1
	}
	closeErr := early.Close()
	var shown any
	if closeErr != nil {
		shown = closeErr.Error()
	}
	return map[string]any{
		"model_calls_before_first_pull": before,
		"event_types":                   eventTypes,
		"early_stop":                    map[string]any{"events_seen": seen, "error": shown, "run_stopped": !early.Next()},
	}
}

// cancelCode: a host tool blocks until its own cancellation fires; the caller cancels mid-run.
func cancelCode(c *ish.Client) any {
	var calls atomic.Int64
	var sawCancel atomic.Bool
	started := make(chan struct{})
	var once sync.Once
	ctx, cancel := context.WithCancel(context.Background())
	go func() {
		select {
		case <-started:
		case <-time.After(5 * time.Second):
		}
		cancel()
	}()
	_, err := c.Run(ctx, probeRequest("wait_for_cancel", func(toolCtx context.Context, _ map[string]any) (any, error) {
		once.Do(func() { close(started) })
		select {
		case <-toolCtx.Done():
			sawCancel.Store(true)
			return nil, toolCtx.Err()
		case <-time.After(10 * time.Second):
			return "never cancelled", nil
		}
	}, &calls))
	// The tool's goroutine may still be finishing after the run returned.
	for range 200 {
		if sawCancel.Load() {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	prompt := "go"
	var preCalls atomic.Int64
	_, precancelled := c.Run(ctx, ish.AgentRequest{UserPrompt: &prompt, ModelProvider: scriptedModel("x", &preCalls)})
	return map[string]any{
		"code":              errorCode(err),
		"error_type":        errorType(err),
		"tool_saw_cancel":   sawCancel.Load(),
		"precancelled_code": errorCode(precancelled),
	}
}

// workflowPendingRaise: a sequence step needing approval, by default and with raise_on_pending_approval.
func workflowPendingRaise(c *ish.Client) any {
	mode := ish.PersistenceCreateRequestModeMemory
	created, err := c.PersistenceCreate(ish.PersistenceCreateRequest{Mode: &mode})
	if err != nil {
		return map[string]any{"error": err.Error()}
	}
	defer c.HandleClose(ish.HandleCloseRequest{Handle: ref(created.Handle)})
	echo, err := ish.NewHostHandlers(map[string]ish.HostHandler{"gate": ish.HostFunc(func(_ context.Context, args map[string]any) (any, error) { return args, nil })})
	if err != nil {
		return map[string]any{"error": err.Error()}
	}
	run := func(workflowID string, raise bool) (json.RawMessage, error) {
		return c.WorkflowSequenceRun(context.Background(), map[string]any{
			"handle": created.Handle, "workflow_id": workflowID, "initial_state": map[string]any{"n": 0},
			"steps":                     []any{map[string]any{"name": "gate", "handler_id": "gate", "durable": true, "requires_approval": true}},
			"raise_on_pending_approval": raise,
		}, echo)
	}
	var status any
	if data, err := run("u_errors_pending_default", false); err == nil {
		var out map[string]any
		_ = json.Unmarshal(data, &out)
		status = out["status"]
	}
	_, raised := run("u_errors_pending_raise", true)
	message := any(nil)
	if raised != nil {
		message = raised.Error()
	}
	return map[string]any{
		"default_status": status,
		"raise":          map[string]any{"code": errorCode(raised), "error_type": errorType(raised), "message": message},
	}
}

func eventBus(c *ish.Client) (string, string, error) {
	bus, err := c.EventsCreate(ish.EventsCreateRequest{})
	if err != nil {
		return "", "", err
	}
	sub, err := c.EventsSubscribe(ish.EventsSubscribeRequest{Handle: ref(bus.Handle)})
	if err != nil || sub.Subscription == nil {
		c.HandleClose(ish.HandleCloseRequest{Handle: ref(bus.Handle)})
		return "", "", err
	}
	return bus.Handle, *sub.Subscription, nil
}

// eventBusWait: a poll waiting on an empty subscription, cancelled mid-wait through its context.
func eventBusWait(c *ish.Client) any {
	bus, subscription, err := eventBus(c)
	if err != nil {
		return map[string]any{"error": err.Error()}
	}
	defer c.HandleClose(ish.HandleCloseRequest{Handle: ref(bus)})
	ctx, cancel := context.WithTimeout(context.Background(), 100*time.Millisecond)
	defer cancel()
	wait := int64(10_000)
	_, err = c.EventsPollAsync(ctx, ish.EventsPollRequest{Subscription: &subscription, WaitMs: &wait}).Wait()
	return map[string]any{"code": errorCode(err)}
}

// jsonNumbers: an integer beyond 2^53 through an untyped field (an event payload), and a payload with a NaN.
func jsonNumbers(c *ish.Client) any {
	bus, subscription, err := eventBus(c)
	if err != nil {
		return map[string]any{"error": err.Error()}
	}
	defer c.HandleClose(ish.HandleCloseRequest{Handle: ref(bus)})
	topic := "n"
	_, err = c.EventsPublish(ish.EventsPublishRequest{Handle: ref(bus), Topic: &topic, Payload: map[string]any{"n": json.Number("9007199254740993")}})
	exact := false
	if err == nil {
		if polled, err := c.EventsPoll(ish.EventsPollRequest{Subscription: &subscription}); err == nil && len(polled.Messages) > 0 {
			exact = strings.Contains(polled.Messages[0], "9007199254740993")
		}
	}
	_, nan := c.EventsPublish(ish.EventsPublishRequest{Handle: ref(bus), Topic: &topic, Payload: map[string]any{"n": math.NaN()}})
	message := any(nil)
	if nan != nil {
		message = nan.Error()
	}
	return map[string]any{"big_integer_exact": exact, "nan": map[string]any{"code": errorCode(nan), "message": message}}
}

// uErrorResults runs the probe of a u-errors case kind (nil for every other kind).
func uErrorResults(client *IshClient, kind string) map[string]any {
	probes := map[string]func(*ish.Client) any{
		"host_tool_approval": hostToolApproval, "stream_pull": streamPull, "cancel_code": cancelCode,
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

// toolErrorResults is the tool_errors result: the caller gets the typed error whose Cause is exactly the host error.
func toolErrorResults(raised error, original error) map[string]any {
	if raised == nil {
		return map[string]any{"raised": false, "original": false, "cause_is_original": false, "error_type": nil}
	}
	var ishErr *ish.Error
	cause := errors.As(raised, &ishErr) && original != nil && ishErr.Unwrap() == original
	return map[string]any{"raised": true, "original": raised == original, "cause_is_original": cause, "error_type": errorType(raised)}
}
