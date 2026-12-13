package tests

import (
	"context"
	"errors"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// When a host step or endpoint error fails the call, the *ish.Error Rust returns carries that error as its Cause, so
// errors.Is / errors.As find the host's own error as they did in 0.1.2.

var errHostSentinel = errors.New("host sentinel failure")

type hostTypedError struct{ code int }

func (e *hostTypedError) Error() string { return "typed host failure" }

func TestWorkflowCallbackStepErrorKeepsTheHostError(t *testing.T) {
	c := open(t)
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	_, err = c.WorkflowCallbackStepRunHandler(context.Background(), ish.WorkflowCallbackStepRunRequest{Handle: store.Handle, WorkflowId: "wf-identity",
		StepName: "charge", StepKey: "k1", Input: map[string]any{"a": 1}}, ish.ExecutorFunc(func(context.Context, any) (any, error) { return nil, errHostSentinel }))
	var ishErr *ish.Error
	if !errors.Is(err, errHostSentinel) || !errors.As(err, &ishErr) || ishErr.Unwrap() != errHostSentinel {
		t.Fatalf("want an *ish.Error whose Cause is the host error, got %#v", err)
	}
	_, err = c.WorkflowCallbackStepRunHandler(context.Background(), ish.WorkflowCallbackStepRunRequest{Handle: store.Handle, WorkflowId: "wf-identity",
		StepName: "charge", StepKey: "k2", Input: map[string]any{"a": 1}}, ish.ExecutorFunc(func(context.Context, any) (any, error) { return nil, &hostTypedError{code: 7} }))
	var typed *hostTypedError
	if !errors.As(err, &typed) || typed.code != 7 {
		t.Fatalf("errors.As must reach the typed host error, got %#v", err)
	}
}

func TestWorkflowStepKeyIsRequired(t *testing.T) {
	c := open(t)
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	called := false
	_, err = c.WorkflowCallbackStepRunHandler(context.Background(), ish.WorkflowCallbackStepRunRequest{Handle: store.Handle, WorkflowId: "wf-key",
		StepName: "charge", Input: map[string]any{"a": 1}}, ish.ExecutorFunc(func(context.Context, any) (any, error) { called = true; return nil, nil }))
	var ishErr *ish.Error
	if !errors.As(err, &ishErr) || ishErr.Code != "invalid_argument" || !strings.Contains(ishErr.Error(), "step_key is required") || called {
		t.Fatalf("a missing step key must fail with Rust's invalid_argument before the step runs: %#v called=%v", err, called)
	}
}

func TestWorkflowGraphStepErrorKeepsTheHostError(t *testing.T) {
	c := open(t)
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	g := ish.NewWorkflowGraphBuilder().Entry("a").AddStep("a", "fails").AddEdge("a", "END").Build()
	_, err = c.WorkflowGraphRunHandlers(context.Background(), ish.WorkflowGraphRunRequest{Graph: g, Handle: store.Handle, WorkflowId: "graph-identity", InitialState: map[string]any{}},
		map[string]ish.StepHandler{"fails": ish.StepFunc(func(context.Context, string, any) (any, error) { return nil, errHostSentinel })}, nil)
	if !errors.Is(err, errHostSentinel) {
		t.Fatalf("want errors.Is(err, sentinel), got %#v", err)
	}
}

// Cancelling the context during a step stops the run before its next step: ctx reaches Rust's cancellation token and
// Rust (not the host) refuses to start step two, failing the run with its own cancellation error.
func TestWorkflowGraphCancellationBetweenStepsStopsTheRun(t *testing.T) {
	c := open(t)
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	g := ish.NewWorkflowGraphBuilder().Entry("a").AddStep("a", "first").AddStep("b", "second").AddStep("c", "third").
		AddEdge("a", "b").AddEdge("b", "c").AddEdge("c", "END").Build()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	var later atomic.Int32
	_, err = c.WorkflowGraphRunHandlers(ctx, ish.WorkflowGraphRunRequest{Graph: g, Handle: store.Handle, WorkflowId: "graph-cancel", InitialState: map[string]any{}},
		map[string]ish.StepHandler{
			"first":  ish.StepFunc(func(context.Context, string, any) (any, error) { cancel(); return map[string]any{"a": 1}, nil }),
			"second": ish.StepFunc(func(context.Context, string, any) (any, error) { later.Add(1); return map[string]any{}, nil }),
			"third":  ish.StepFunc(func(context.Context, string, any) (any, error) { later.Add(1); return map[string]any{}, nil }),
		}, nil)
	if err == nil || !strings.Contains(err.Error(), "workflow graph cancelled") {
		t.Fatalf("want Rust's workflow graph cancellation, got %#v", err)
	}
	if later.Load() != 0 {
		t.Fatalf("%d step handlers ran after cancellation", later.Load())
	}
}

func TestA2AEndpointErrorKeepsTheHostError(t *testing.T) {
	c := open(t)
	router, err := ish.NewA2ARouter(c, ish.A2aCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = router.Close() })
	if err := router.RegisterEndpoint("bad", ish.HostFunc(func(context.Context, map[string]any) (any, error) { return nil, errHostSentinel })); err != nil {
		t.Fatal(err)
	}
	message, err := router.CreateMessage(ish.A2aMessageCreateRequest{Sender: ptr("c"), Recipient: ptr("bad"), Action: ptr("a")})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := router.Send(context.Background(), message); !errors.Is(err, errHostSentinel) {
		t.Fatalf("want errors.Is(err, sentinel), got %#v", err)
	}
}

func TestSideEffectErrorKeepsTheHostError(t *testing.T) {
	c := open(t)
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	effects, err := ish.NewTransactionalSideEffect(store)
	if err != nil {
		t.Fatal(err)
	}
	req := ish.TransactionalSideEffectRunRequest{IntentId: "identity", StepId: "step", IdempotencyKey: "identity-key", ToolName: "charge",
		Arguments: map[string]any{"amount": 7}, CapabilityTier: ish.TransactionalSideEffectRunRequestCapabilityTierStableIdempotency}
	_, err = effects.Execute(context.Background(), req, ish.ExecutorFunc(func(context.Context, any) (any, error) {
		return nil, errHostSentinel
	}), nil)
	if !errors.Is(err, errHostSentinel) {
		t.Fatalf("want errors.Is(err, sentinel), got %#v", err)
	}
}
