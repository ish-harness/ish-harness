package tests

// The error, callback-failure, streaming and cancellation contract (u-errors): Rust owns every text, code and
// classification; the SDK reports host failures as {type, message, code?, details?} and marshals the rest.

import (
	"context"
	"encoding/json"
	"errors"
	"math"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/native"
)

func TestFailureReportCarriesTheTypedErrorCodeAndDetails(t *testing.T) {
	var plain map[string]any
	if err := json.Unmarshal([]byte(native.Report(errors.New("boom"))), &plain); err != nil || plain["message"] != "boom" || plain["code"] != nil {
		t.Fatalf("plain report %v %v", plain, err)
	}
	approval := ish.NewApprovalRequiredError("Approval required: sign", map[string]any{"reason": "sign"}, nil)
	var typed map[string]any
	if err := json.Unmarshal([]byte(native.Report(approval)), &typed); err != nil {
		t.Fatal(err)
	}
	details, _ := typed["details"].(map[string]any)
	if typed["type"] != "ApprovalRequiredError" || typed["code"] != "approval_required" || typed["message"] != "Approval required: sign" || details["reason"] != "sign" {
		t.Fatalf("typed report %v", typed)
	}
	// The constructor fills the typed members from the details; the text is the message as given.
	if approval.Reason != "sign" || approval.Error() != "Approval required: sign" || !errors.Is(approval, ish.ErrApprovalRequired) {
		t.Fatalf("constructor %+v", approval)
	}
}

// probeAgent is the conformance probe: call 1 asks for tool `tool` with {"value":"x"}, later calls answer "done".
func probeAgent(tool string, execute ish.ToolFunc, seen *[]string) ish.AgentRequest {
	return ish.AgentRequest{
		UserPrompt:    ptr("go"),
		Tools:         []ish.Tool{{Name: tool, Parameters: objectSchema(), Execute: execute}},
		ModelProvider: mapModel(probeModel(tool, seen)),
	}
}

// probeModel calls tool once, then answers "done"; seen collects the tool messages it is shown.
func probeModel(tool string, seen *[]string) func(context.Context, map[string]any) (map[string]any, error) {
	var calls atomic.Int64
	return func(_ context.Context, req map[string]any) (map[string]any, error) {
		if seen != nil {
			for _, content := range toolMessages(req) {
				*seen = append(*seen, content)
			}
		}
		if calls.Add(1) == 1 {
			return modelReply("", toolCall("c1", tool, map[string]any{"value": "x"})), nil
		}
		return modelReply("done"), nil
	}
}

func TestHostToolApprovalEndsTheRunWithRustsApprovalError(t *testing.T) {
	c := open(t)
	var thrown error
	_, err := c.Run(context.Background(), probeAgent("ship", func(context.Context, map[string]any) (any, error) {
		thrown = ish.NewApprovalRequiredError("Approval required: needs sign-off", map[string]any{"reason": "needs sign-off"}, nil)
		return nil, thrown
	}, nil))
	var ishErr *ish.Error
	var approval *ish.ApprovalRequiredError
	if !errors.As(err, &ishErr) || ishErr.Code != "approval_required" || err.Error() != "Approval required: needs sign-off" ||
		!errors.As(err, &approval) || approval.Reason != "needs sign-off" || ishErr.Unwrap() != thrown {
		t.Fatalf("err=%#v", err)
	}
}

func TestToolFailureReportAndRaiseModes(t *testing.T) {
	c := open(t)
	failure := errors.New("conformance tool failure")
	failing := func(context.Context, map[string]any) (any, error) { return nil, failure }
	var seen []string
	if _, err := c.Run(context.Background(), probeAgent("failing_lookup", failing, &seen)); err != nil ||
		len(seen) != 1 || seen[0] != "Error executing tool 'failing_lookup': conformance tool failure" {
		t.Fatalf("report mode: err=%v model saw %q", err, seen)
	}
	req := probeAgent("failing_lookup", failing, nil)
	req.ToolErrors = ptr(ish.AgentRunRequestToolErrorsRaise)
	_, err := c.Run(context.Background(), req)
	var ishErr *ish.Error
	if !errors.As(err, &ishErr) || !errors.Is(err, ish.ErrHostCallbackFailed) || ishErr.Unwrap() != failure || !strings.Contains(err.Error(), "conformance tool failure") {
		t.Fatalf("raise mode: %#v", err)
	}
}

func TestModelAndLifecycleFailuresReachRustWithTheirMessage(t *testing.T) {
	c := open(t)
	_, err := c.Run(context.Background(), ish.AgentRequest{
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) { return modelReply("ok"), nil }),
		Lifecycle: func(_ context.Context, req map[string]any) (any, bool, error) {
			return nil, false, errors.New("hook exploded")
		},
	})
	if err == nil || !strings.Contains(err.Error(), "hook exploded") || strings.Contains(err.Error(), `"type"`) {
		t.Fatalf("lifecycle failure text: %v", err)
	}
}

func TestStreamEventsIsLazyAndPullsRustsEvents(t *testing.T) {
	c := open(t)
	var modelCalls atomic.Int64
	req := probeAgent("lookup", func(context.Context, map[string]any) (any, error) { return "found", nil }, nil)
	model := probeModel("lookup", nil)
	req.ModelProvider = mapModel(func(ctx context.Context, r map[string]any) (map[string]any, error) {
		modelCalls.Add(1)
		return model(ctx, r)
	})
	s := c.Stream(context.Background(), req)
	time.Sleep(50 * time.Millisecond)
	if modelCalls.Load() != 0 {
		t.Fatal("the run must start at the first pull")
	}
	var types []any
	for event := range s.All() {
		types = append(types, event.EventType)
	}
	res, err := s.Result()
	if err != nil || res.Content != "done" || len(types) == 0 || types[len(types)-1] != "done" {
		t.Fatalf("types=%v res=%+v err=%v", types, res, err)
	}
}

func TestStreamEarlyStopCancelsTheRunWithoutAnError(t *testing.T) {
	c := open(t)
	var toolCtxDone atomic.Bool
	s := c.Stream(context.Background(), probeAgent("lookup", func(ctx context.Context, _ map[string]any) (any, error) {
		select {
		case <-ctx.Done():
			toolCtxDone.Store(true)
			return nil, ctx.Err()
		case <-time.After(5 * time.Second):
			return "slow", nil
		}
	}, nil))
	if !s.Next() {
		t.Fatalf("no first event: %v", s.Err())
	}
	start := time.Now()
	if err := s.Close(); err != nil || time.Since(start) > 3*time.Second || s.Next() {
		t.Fatalf("close: %v after %v", err, time.Since(start))
	}
}

func TestStreamConsumerFailureIsRustsStreamHandlerFailedWithTheCause(t *testing.T) {
	c := open(t)
	consumer := errors.New("consumer broke")
	_, err := c.StreamTo(context.Background(), probeAgent("lookup", func(context.Context, map[string]any) (any, error) {
		time.Sleep(100 * time.Millisecond)
		return "found", nil
	}, nil), ish.EventFunc(func(ish.StreamEvent) error { return consumer }))
	var ishErr *ish.Error
	if !errors.Is(err, ish.ErrStreamHandlerFailed) || !errors.As(err, &ishErr) || ishErr.Unwrap() != consumer {
		t.Fatalf("err=%#v", err)
	}
}

func TestCancelReachesTheRunningHostCallbackWithOneCode(t *testing.T) {
	c := open(t)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	var sawCancel atomic.Bool
	_, err := c.Run(ctx, probeAgent("wait", func(toolCtx context.Context, _ map[string]any) (any, error) {
		go cancel()
		select {
		case <-toolCtx.Done():
			sawCancel.Store(true)
			return nil, toolCtx.Err()
		case <-time.After(5 * time.Second):
			return "never", nil
		}
	}, nil))
	var ishErr *ish.Error
	if !errors.As(err, &ishErr) || ishErr.Code != "stream_cancelled" || !errors.Is(err, ish.ErrCancelled) {
		t.Fatalf("err=%#v", err)
	}
	for range 100 {
		if sawCancel.Load() {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	if !sawCancel.Load() {
		t.Fatal("the host tool's context was not cancelled")
	}
	// A context cancelled before the call: Rust checks it and fails with the same code.
	_, err = c.Run(ctx, ish.AgentRequest{ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) { return modelReply("x"), nil })})
	if !errors.Is(err, ish.ErrCancelled) {
		t.Fatalf("pre-cancelled: %#v", err)
	}
}

func TestEventsPollContextEndsAWaitWithStreamCancelled(t *testing.T) {
	c := open(t)
	bus, err := c.EventsCreate(ish.EventsCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer c.HandleClose(ish.HandleCloseRequest{Handle: bus.Handle})
	sub, err := c.EventsSubscribe(ish.EventsSubscribeRequest{Handle: bus.Handle})
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 100*time.Millisecond)
	defer cancel()
	start := time.Now()
	_, err = c.EventsPollAsync(ctx, ish.EventsPollRequest{Subscription: sub.Subscription, WaitMs: ptr(int64(10_000))}).Wait()
	if !errors.Is(err, ish.ErrCancelled) || time.Since(start) > 5*time.Second {
		t.Fatalf("err=%v after %v", err, time.Since(start))
	}
}

func TestJSONNumbersAreExactAndNonFiniteFloatsAreRustsToReject(t *testing.T) {
	c := open(t)
	bus, err := c.EventsCreate(ish.EventsCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer c.HandleClose(ish.HandleCloseRequest{Handle: bus.Handle})
	sub, err := c.EventsSubscribe(ish.EventsSubscribeRequest{Handle: bus.Handle})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := c.EventsPublish(ish.EventsPublishRequest{Handle: bus.Handle, Topic: ptr("n"), Payload: map[string]any{"n": json.Number("9007199254740993")}}); err != nil {
		t.Fatal(err)
	}
	polled, err := c.EventsPoll(ish.EventsPollRequest{Subscription: sub.Subscription})
	if err != nil || len(polled.Messages) != 1 || !strings.Contains(polled.Messages[0], "9007199254740993") {
		t.Fatalf("polled=%+v err=%v", polled, err)
	}
	for _, value := range []float64{math.NaN(), math.Inf(1), math.Inf(-1)} {
		_, err := c.EventsPublish(ish.EventsPublishRequest{Handle: bus.Handle, Topic: ptr("n"), Payload: map[string]any{"n": []any{value}}})
		var ishErr *ish.Error
		if !errors.As(err, &ishErr) || ishErr.Code != "invalid_argument" || err.Error() != "payload contains a non-finite number (NaN or Infinity)" {
			t.Fatalf("%v: %#v", value, err)
		}
	}
}

func TestWorkflowRaiseOnPendingApprovalIsPassedToRust(t *testing.T) {
	c := open(t)
	mode := ish.PersistenceCreateRequestModeMemory
	store, err := c.PersistenceCreate(ish.PersistenceCreateRequest{Mode: &mode})
	if err != nil {
		t.Fatal(err)
	}
	defer c.HandleClose(ish.HandleCloseRequest{Handle: store.Handle})
	echo := hostHandlers(t, map[string]ish.HostHandler{"gate": ish.HostFunc(func(_ context.Context, args map[string]any) (any, error) { return args, nil })})
	run := func(id string, raise any) (json.RawMessage, error) {
		req := map[string]any{"handle": store.Handle, "workflow_id": id, "initial_state": map[string]any{},
			"steps": []any{map[string]any{"name": "gate", "handler_id": "gate", "durable": true, "requires_approval": true}}}
		if raise != nil {
			req["raise_on_pending_approval"] = raise
		}
		return c.WorkflowSequenceRun(context.Background(), req, echo)
	}
	if data, err := run("seq-default", nil); err != nil || !strings.Contains(string(data), `"pending_approval"`) {
		t.Fatalf("default: %s %v", data, err)
	}
	data, err := run("seq-raise", true)
	var approval *ish.ApprovalRequiredError
	if data != nil || !errors.As(err, &approval) || approval.StepName != "gate" || !strings.HasPrefix(err.Error(), "Approval required: ") {
		t.Fatalf("raise: %s %#v", data, err)
	}
}
