package tests

import (
	"context"
	"errors"
	"sync"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// invalidArgument fails unless err is the standard invalid-argument error.
func invalidArgument(t *testing.T, what string, err error) {
	t.Helper()
	var view *ish.InvalidArgumentError
	if !errors.Is(err, ish.ErrInvalidArgument) || !errors.As(err, &view) || view.Code() != "invalid_argument" {
		t.Fatalf("%s: want the invalid-argument error, got %T %v", what, err, err)
	}
}

// panicsInvalidArgument fails unless fn panics with the invalid-argument error.
func panicsInvalidArgument(t *testing.T, what string, fn func()) {
	t.Helper()
	defer func() {
		t.Helper()
		err, _ := recover().(error)
		invalidArgument(t, what, err)
	}()
	fn()
}

// A nil func wrapped in any Func handler type is no handler: every call that is given one rejects it with the
// invalid-argument error, as the other SDKs reject a null handler, and never serves it.
func TestANilFuncWrappedAsAHandlerIsRejected(t *testing.T) {
	c, ctx := open(t), context.Background()

	for name, execute := range map[string]ish.ToolHandler{"ToolFunc": ish.ToolFunc(nil), "AsyncToolFunc": ish.AsyncToolFunc(nil)} {
		_, err := ish.NewTool("echo", execute, nil)
		invalidArgument(t, "NewTool "+name, err)
		_, err = ish.NewWorkflow(execute, map[string]any{"name": "flow"})
		invalidArgument(t, "NewWorkflow "+name, err)
		_, err = ish.NewRunner(ish.RunnerOptions{Workflows: map[string]ish.Tool{"flow": {Name: "flow", Execute: execute}}})
		invalidArgument(t, "NewRunner workflow "+name, err)
		req := scriptedEcho(ish.Tool{Name: "echo", Execute: execute})
		_, err = c.Run(ctx, req)
		invalidArgument(t, "Tool.Execute "+name, err)
	}
	// A tool without an executor is still an operation tool, not an error.
	if tool, err := ish.NewTool("echo", nil, nil); err != nil || tool.Execute != nil {
		t.Fatalf("NewTool without an executor: %v %v", tool, err)
	}

	for name, execute := range map[string]ish.HostSubagentHandler{"HostSubagentFunc": ish.HostSubagentFunc(nil), "AsyncHostSubagentFunc": ish.AsyncHostSubagentFunc(nil)} {
		_, err := ish.NewHostSubagent("helper", "helps", execute, nil)
		invalidArgument(t, "NewHostSubagent "+name, err)
		_, err = ish.NewSubagent(execute, nil, map[string]any{"name": "helper"})
		invalidArgument(t, "NewSubagent "+name, err)
	}
	_, err := ish.NewHostSubagent("helper", "helps", nil, nil)
	invalidArgument(t, "NewHostSubagent nil", err)

	for name, policy := range map[string]ish.PolicyDecisionHandler{"PolicyDecisionFunc": ish.PolicyDecisionFunc(nil), "AsyncPolicyDecisionFunc": ish.AsyncPolicyDecisionFunc(nil)} {
		_, err := c.RunWithPolicy(ctx, scriptedEcho(echoTool("echo", &[]string{}, &sync.Mutex{})), policy)
		invalidArgument(t, "RunWithPolicy "+name, err)
		_, err = ish.NewRunner(ish.RunnerOptions{PolicyEngine: policy})
		invalidArgument(t, "NewRunner PolicyEngine "+name, err)
		req := scriptedEcho(echoTool("echo", &[]string{}, &sync.Mutex{}))
		req.PolicyEngine = policy
		_, err = c.Run(ctx, req)
		invalidArgument(t, "AgentRequest.PolicyEngine "+name, err)
		dp, err := ish.NewDataPlanePolicy(c, ish.DataPolicyCreateRequest{})
		if err != nil {
			t.Fatal(err)
		}
		_, err = dp.WithEngine(policy)
		invalidArgument(t, "WithEngine "+name, err)
		dp.Close()
	}

	for name, onEvent := range map[string]ish.EventHandler{"EventFunc": ish.EventFunc(nil), "AsyncEventFunc": ish.AsyncEventFunc(nil)} {
		_, err := c.StreamTo(ctx, scriptedEcho(echoTool("echo", &[]string{}, &sync.Mutex{})), onEvent)
		invalidArgument(t, "StreamTo "+name, err)
	}
	for name, onFrame := range map[string]ish.FrameHandler{"FrameFunc": ish.FrameFunc(nil), "AsyncFrameFunc": ish.AsyncFrameFunc(nil), "nil": nil} {
		_, err := c.StreamSseTo(ctx, scriptedEcho(echoTool("echo", &[]string{}, &sync.Mutex{})), onFrame)
		invalidArgument(t, "StreamSseTo "+name, err)
	}

	for name, handler := range map[string]ish.HostHandler{"HostFunc": ish.HostFunc(nil), "AsyncHostFunc": ish.AsyncHostFunc(nil)} {
		var table ish.HostHandlers
		invalidArgument(t, "HostHandlers.Add "+name, table.Add("h", handler))
		_, err := ish.NewHostHandlers(map[string]ish.HostHandler{"h": handler})
		invalidArgument(t, "NewHostHandlers "+name, err)
		server := ish.NewMcpServer(c, "go-nil", "1")
		invalidArgument(t, "McpServer.AddTool "+name, server.AddTool(map[string]any{"name": "t"}, handler))
		panicsInvalidArgument(t, "McpServer.SetCompletion "+name, func() { server.SetCompletion(handler) })
		router, err := ish.NewA2ARouter(c, ish.A2aCreateRequest{})
		if err != nil {
			t.Fatal(err)
		}
		invalidArgument(t, "A2ARouter.RegisterEndpoint "+name, router.RegisterEndpoint("e", handler))
		router.Close()
		dp, err := ish.NewDataPlanePolicy(c, ish.DataPolicyCreateRequest{})
		if err != nil {
			t.Fatal(err)
		}
		_, err = dp.CheckWithEngine(ctx, ish.DataPolicyEngineCheckRequest{}, handler)
		invalidArgument(t, "CheckWithEngine "+name, err)
		dp.Close()
	}

	for name, step := range map[string]ish.StepHandler{"StepFunc": ish.StepFunc(nil), "AsyncStepFunc": ish.AsyncStepFunc(nil)} {
		_, err := c.WorkflowSequenceRunHandlers(ctx, map[string]any{}, map[string]ish.StepHandler{"s": step}, nil)
		invalidArgument(t, "WorkflowSequenceRunHandlers "+name, err)
		_, err = c.WorkflowGraphRunHandlers(ctx, ish.WorkflowGraphRunRequest{}, nil, step)
		invalidArgument(t, "WorkflowGraphRunHandlers fallback "+name, err)
	}

	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	for name, execute := range map[string]ish.ExecutorHandler{"ExecutorFunc": ish.ExecutorFunc(nil), "AsyncExecutorFunc": ish.AsyncExecutorFunc(nil)} {
		_, err := c.WorkflowCallbackStepRunHandler(ctx, ish.WorkflowCallbackStepRunRequest{}, execute)
		invalidArgument(t, "WorkflowCallbackStepRunHandler "+name, err)
		effects, err := ish.NewTransactionalSideEffect(store)
		if err != nil {
			t.Fatal(err)
		}
		_, err = effects.Execute(ctx, ish.TransactionalSideEffectRunRequest{}, execute, nil)
		invalidArgument(t, "TransactionalSideEffect.Execute "+name, err)
		ok := ish.ExecutorFunc(func(context.Context, any) (any, error) { return nil, nil })
		_, err = effects.Execute(ctx, ish.TransactionalSideEffectRunRequest{}, ok, execute)
		invalidArgument(t, "TransactionalSideEffect.Execute statusLookup "+name, err)
		w, err := ish.NewDurableWorkflow(nil, "w-nil", ish.PersistenceCreateRequest{}, store)
		if err != nil {
			t.Fatal(err)
		}
		panicsInvalidArgument(t, "DurableWorkflow.AddStep "+name, func() { w.AddStep("s", execute, nil) })
	}

	for name, handler := range map[string]ish.AsyncSubagentHandler{"SubagentFunc": ish.SubagentFunc(nil), "AsyncSubagentFunc": ish.AsyncSubagentFunc(nil)} {
		_, err := ish.NewAsyncDelegationFleet(map[string]ish.AsyncSubagentHandler{"worker": handler}, "", nil, nil)
		invalidArgument(t, "NewAsyncDelegationFleet "+name, err)
	}
}
