package tests

import (
	"context"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func echoRunner(t *testing.T, options ish.RunnerOptions) *ish.Runner {
	t.Helper()
	runner, err := ish.NewRunner(options)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { runner.Close(true) })
	return runner
}

func answerModel(content string) func(context.Context, map[string]any) (map[string]any, error) {
	return func(_ context.Context, _ map[string]any) (map[string]any, error) { return modelReply(content), nil }
}

// A Runner runs agent.run with its typed options under the run's own fields, in every form.
func TestRunnerRunsStreamsAndCloses(t *testing.T) {
	ctx := context.Background()
	maxTurns := int64(3)
	runner := echoRunner(t, ish.RunnerOptions{ModelProvider: mapModel(answerModel("done")), MaxTurns: &maxTurns})
	runner.SourceData = map[string]string{"k": "v"}
	run := ish.RunnerRunRequest{AgentName: ptr("runner-agent"), SystemPrompt: ptr("sys"), UserPrompt: ptr("go")}
	result, err := runner.Run(ctx, run)
	if err != nil || result.Content != "done" || result.TraceId == "" || len(result.History) == 0 {
		t.Fatalf("run %+v %v", result, err)
	}
	if len(runner.CurrentHistory) != len(result.History) {
		t.Fatalf("current history %d, result history %d", len(runner.CurrentHistory), len(result.History))
	}
	async, err := runner.RunAsync(ctx, run).Wait()
	if err != nil || async.Content != "done" {
		t.Fatalf("async %+v %v", async, err)
	}
	stream := runner.Stream(ctx, run)
	events := 0
	for stream.Next() {
		events++
	}
	if _, err := stream.Result(); err != nil || events == 0 {
		t.Fatalf("stream %d %v", events, err)
	}
	if err := runner.Close(true); err != nil {
		t.Fatal(err)
	}
	if _, err := runner.Run(ctx, run); err == nil {
		t.Fatal("a closed runner ran")
	}
}

// An unsupported primitive is refused.
func TestRunnerRefusesAPrimitiveItCannotServe(t *testing.T) {
	if _, err := ish.NewRunner(ish.RunnerOptions{Primitives: map[string]any{"x": 1}}); err == nil {
		t.Fatal("a runner accepted a numeric primitive")
	}
}

// The runner's lifecycle hook (blocking or asynchronous) is called by its runs.
func TestRunnerLifecycleHookIsCalledByItsRuns(t *testing.T) {
	ctx := context.Background()
	var events []any
	runner := echoRunner(t, ish.RunnerOptions{ModelProvider: mapModel(answerModel("done")),
		Lifecycle: func(_ context.Context, request map[string]any) (any, bool, error) {
			events = append(events, request["event"])
			return nil, false, nil
		}})
	if result, err := runner.Run(ctx, ish.RunnerRunRequest{UserPrompt: ptr("go")}); err != nil || result.Content != "done" {
		t.Fatalf("run %+v %v", result, err)
	}
	if len(events) == 0 {
		t.Fatal("the runner's lifecycle hook was not called")
	}
	var async []any
	runner = echoRunner(t, ish.RunnerOptions{ModelProvider: mapModel(answerModel("done")),
		LifecycleAsync: func(_ context.Context, request map[string]any) *ish.Future[any] {
			async = append(async, request["event"])
			future, resolve := ish.NewFuture[any]()
			resolve(nil, nil)
			return future
		}})
	if _, err := runner.RunAsync(ctx, ish.RunnerRunRequest{UserPrompt: ptr("go")}).Wait(); err != nil || len(async) == 0 {
		t.Fatalf("async lifecycle hook: events=%v err=%v", async, err)
	}
}

// WithDelegation's scope is a context carrying the delegation until it is closed.
func TestDelegationScopeRestoresTheParentDelegationWhenClosed(t *testing.T) {
	parent := ish.WithDelegation(context.Background(), map[string]any{"agent": "parent"})
	scope := ish.WithDelegation(parent, map[string]any{"agent": "child"})
	var ctx context.Context = scope
	if d := ish.DelegationFromContext(ctx); d["agent"] != "child" {
		t.Fatalf("inside the scope: %v", d)
	}
	scope.Close()
	scope.Close()
	if d := ish.DelegationFromContext(ctx); d["agent"] != "parent" {
		t.Fatalf("after Close: %v", d)
	}
	parent.Close()
	if d := ish.DelegationFromContext(ctx); d != nil {
		t.Fatalf("after closing every scope: %v", d)
	}
}

// NewAgentRequest copies the fields and host callbacks; registrations added to the copy leave the original unchanged.
func TestNewAgentRequestCopiesTheFieldsAndCallbacks(t *testing.T) {
	hook := func(context.Context, map[string]any) (any, bool, error) { return nil, false, nil }
	original := ish.AgentRequest{UserPrompt: ptr("go"), Lifecycle: hook, ModelProvider: mapModel(answerModel("copied"))}
	original.AddTool(ish.Tool{Name: "a"})
	copied := ish.NewAgentRequest(original)
	copied.AddTool(ish.Tool{Name: "b"})
	if copied.UserPrompt == nil || *copied.UserPrompt != "go" || copied.Lifecycle == nil || copied.ModelProvider == nil {
		t.Fatalf("copy lost members: %+v", copied)
	}
	if len(original.Tools) != 1 || len(copied.Tools) != 2 {
		t.Fatalf("registrations alias: original %d copy %d", len(original.Tools), len(copied.Tools))
	}
}
