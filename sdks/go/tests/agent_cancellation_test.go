package tests

import (
	"context"
	"errors"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// Run cancellation reaches the host: the ctx given to ModelFunc and to tool Execute functions is the run's
// context, and Rust abandons an in-flight read-only (unstaged) tool at once while it awaits a mutating one.

func TestAgentCancellationCancelsTheModelContext(t *testing.T) {
	c := open(t)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	var modelCtxErr atomic.Value
	start := time.Now()
	_, err := c.Run(ctx, ish.AgentRequest{Model: func(mctx context.Context, _ map[string]any) (map[string]any, error) {
		go cancel()
		select {
		case <-mctx.Done():
			modelCtxErr.Store(mctx.Err())
			return nil, mctx.Err()
		case <-time.After(5 * time.Second):
			return modelReply("late"), nil
		}
	}})
	if err == nil || time.Since(start) > 3*time.Second {
		t.Fatalf("the run must stop with the model's context: err=%v after %v", err, time.Since(start))
	}
	if got, _ := modelCtxErr.Load().(error); !errors.Is(got, context.Canceled) {
		t.Fatalf("model ctx err=%v", got)
	}
}

// blockingTool returns a tool that signals started, records its context's cancellation and then waits for release.
func blockingTool(name string, readOnly bool, started, cancelled chan struct{}, release <-chan struct{}, finished *atomic.Bool) ish.AgentTool {
	d := objectTool(name)
	d.ReadOnly = ptr(readOnly)
	return ish.AgentTool{Descriptor: d, Execute: func(ctx context.Context, _ map[string]any) (any, error) {
		close(started)
		select {
		case <-ctx.Done():
			close(cancelled)
		case <-time.After(5 * time.Second):
		}
		<-release
		finished.Store(true)
		return "done", nil
	}}
}

func runWithTool(t *testing.T, tool ish.AgentTool, started <-chan struct{}) (error, time.Duration) {
	c := open(t)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go func() { <-started; cancel() }()
	turn := 0
	begin := time.Now()
	_, err := c.Run(ctx, ish.AgentRequest{
		Tools: []ish.AgentTool{tool},
		Model: func(context.Context, map[string]any) (map[string]any, error) {
			turn++
			if turn == 1 {
				return modelReply("", toolCall("t1", tool.Descriptor.Name, map[string]any{})), nil
			}
			return modelReply("after tool"), nil
		},
	})
	return err, time.Since(begin)
}

func TestAgentCancellationInterruptsAnInFlightReadOnlyTool(t *testing.T) {
	started, cancelled, release := make(chan struct{}), make(chan struct{}), make(chan struct{})
	var finished atomic.Bool
	err, took := runWithTool(t, blockingTool("lookup", true, started, cancelled, release, &finished), started)
	// Rust abandoned the read-only call: the run ended while the tool is still blocked.
	if err == nil || finished.Load() || took > 3*time.Second {
		t.Fatalf("err=%v finished=%v took=%v", err, finished.Load(), took)
	}
	select {
	case <-cancelled:
	case <-time.After(3 * time.Second):
		t.Fatal("the tool's context was not cancelled")
	}
	close(release)
}

func TestAgentCancellationAwaitsAnInFlightMutatingTool(t *testing.T) {
	started, cancelled, release := make(chan struct{}), make(chan struct{}), make(chan struct{})
	var finished atomic.Bool
	go func() { <-cancelled; time.Sleep(100 * time.Millisecond); close(release) }()
	err, _ := runWithTool(t, blockingTool("write", false, started, cancelled, release, &finished), started)
	// A mutating tool is awaited: the run returns only after it finished, then stops as cancelled.
	if !finished.Load() {
		t.Fatalf("the mutating tool must finish before the run returns (err=%v)", err)
	}
	if err == nil {
		t.Fatal("the run must still end cancelled")
	}
}

func TestAgentDelegationCycleIsRefusedByRust(t *testing.T) {
	c := open(t)
	// A delegates to B, B delegates back to A. B's run carries the chain [A, B], so Rust refuses its `task` call to A
	// before it reaches the host.
	var mu sync.Mutex
	executed := []string{}
	toolResults := []string{}
	var runAgent func(ctx context.Context, name, target string) error
	runAgent = func(ctx context.Context, name, target string) error {
		turn := 0
		_, err := c.Run(ctx, ish.AgentRequest{
			Request: ish.AgentRunRequest{AgentName: ptr(name), UserPrompt: ptr("go")},
			Subagents: []ish.AgentSubagent{{Name: target, Description: "d", Execute: func(ctx context.Context, _ map[string]any) (any, error) {
				mu.Lock()
				executed = append(executed, name+"->"+target)
				mu.Unlock()
				return "child finished", runAgent(ctx, target, name)
			}}},
			Model: func(_ context.Context, req map[string]any) (map[string]any, error) {
				turn++
				if turn == 1 {
					return modelReply("", toolCall("d", "task", map[string]any{"subagent_name": target, "prompt": "p"})), nil
				}
				mu.Lock()
				toolResults = append(toolResults, toolMessages(req)["task"])
				mu.Unlock()
				return modelReply("done"), nil
			},
		})
		return err
	}
	// The refusal (code subagent_cycle) is fatal, as a refused depth is: it ends B's run and then A's.
	err := runAgent(context.Background(), "A", "B")
	var failed *ish.Error
	if !errors.As(err, &failed) || failed.Code != "subagent_cycle" || !strings.Contains(err.Error(), "Circular subagent delegation detected: A -> B") {
		t.Fatalf("the cycle must end every run with subagent_cycle: %v", err)
	}
	if strings.Join(executed, ",") != "A->B" {
		t.Fatalf("only A->B may reach the host: %v", executed)
	}
	if len(toolResults) != 0 {
		t.Fatalf("no model may see a tool result after the refusal: %q", toolResults)
	}
}

func TestAgentDelegationDepthLimitIsRefusedByRust(t *testing.T) {
	c := open(t)
	// max_depth 1 on the root: its child (depth 1) may run, the grandchild (depth 2) is refused.
	depthErrs := []error{}
	var runAgent func(ctx context.Context, level int, maxDepth *int64) error
	runAgent = func(ctx context.Context, level int, maxDepth *int64) error {
		turn := 0
		_, err := c.Run(ctx, ish.AgentRequest{
			Request: ish.AgentRunRequest{AgentName: ptr("level" + string(rune('0'+level))), UserPrompt: ptr("go"), MaxDepth: maxDepth},
			Subagents: []ish.AgentSubagent{{Name: "next", Description: "d", Execute: func(ctx context.Context, _ map[string]any) (any, error) {
				if err := runAgent(ctx, level+1, nil); err != nil {
					depthErrs = append(depthErrs, err)
				}
				return "ok", nil
			}}},
			Model: func(context.Context, map[string]any) (map[string]any, error) {
				turn++
				if turn == 1 {
					return modelReply("", toolCall("n", "task", map[string]any{"subagent_name": "next", "prompt": "p"})), nil
				}
				return modelReply("done"), nil
			},
		})
		return err
	}
	if err := runAgent(context.Background(), 0, ptr(int64(1))); err != nil {
		t.Fatal(err)
	}
	if len(depthErrs) != 1 || !strings.Contains(depthErrs[0].Error(), "exceeded max_depth=1") {
		t.Fatalf("exactly the grandchild must be refused: %v", depthErrs)
	}
}
