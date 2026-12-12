package tests

import (
	"context"
	"errors"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// scriptedEcho is a request whose model calls echo once and then answers "done".
func scriptedEcho(echo ish.AgentTool) ish.AgentRequest {
	turn := 0
	var mu sync.Mutex
	return ish.AgentRequest{
		Request: ish.AgentRunRequest{UserPrompt: ptr("go")},
		Tools:   []ish.AgentTool{echo},
		Model: func(_ context.Context, _ map[string]any) (map[string]any, error) {
			mu.Lock()
			defer mu.Unlock()
			turn++
			if turn == 1 {
				return map[string]any{"tool_calls": []any{map[string]any{"id": "c1", "name": "echo", "arguments": map[string]any{"value": "x"}}}}, nil
			}
			return modelReply("done"), nil
		},
	}
}

func pendingEcho(delay time.Duration) ish.AgentTool {
	tool := echoTool("echo", &[]string{}, &sync.Mutex{})
	tool.Execute, tool.ExecuteAsync = nil, func(_ context.Context, _ map[string]any) *ish.Future[any] {
		return ish.Go(func() (any, error) {
			time.Sleep(delay)
			return "echo:async", nil
		})
	}
	return tool
}

// Every call has a blocking and an asynchronous form with the same result.
func TestEveryAgentCallHasBlockingAndAsyncForms(t *testing.T) {
	c, ctx := open(t), context.Background()
	agent := ish.NewAgent(c)
	allow := func(map[string]any) (any, error) { return true, nil }
	echo := func() ish.AgentRequest { return scriptedEcho(echoTool("echo", &[]string{}, &sync.Mutex{})) }
	run, err := agent.Run(ctx, defaults(agent, echo()))
	runAsync, errAsync := agent.RunAsync(ctx, defaults(agent, echo())).Wait()
	if err != nil || errAsync != nil || run.Content != runAsync.Content {
		t.Fatalf("run %v %v / %v %v", run, err, runAsync, errAsync)
	}
	policy, err := c.RunWithPolicy(ctx, echo(), allow)
	policyAsync, errAsync := c.RunWithPolicyAsync(ctx, echo(), allow).Wait()
	if err != nil || errAsync != nil || policy.Content != run.Content || policyAsync.Content != run.Content {
		t.Fatalf("run_with_policy %v %v / %v %v", policy, err, policyAsync, errAsync)
	}
	count := func(start func(func(map[string]any) error) *ish.Future[*ish.AgentRunResponse]) int {
		var mu sync.Mutex
		n := 0
		if _, err := start(func(map[string]any) error { mu.Lock(); n++; mu.Unlock(); return nil }).Wait(); err != nil {
			t.Fatal(err)
		}
		return n
	}
	streamed := 0
	if _, err := agent.Stream(ctx, defaults(agent, echo()), func(map[string]any) error { streamed++; return nil }); err != nil {
		t.Fatal(err)
	}
	asyncStreamed := count(func(f func(map[string]any) error) *ish.Future[*ish.AgentRunResponse] {
		return agent.StreamAsync(ctx, defaults(agent, echo()), f)
	})
	policyStreamed := count(func(f func(map[string]any) error) *ish.Future[*ish.AgentRunResponse] {
		return c.StreamWithPolicyAsync(ctx, echo(), f, allow)
	})
	frames := 0
	sse := agent.StreamSSEAsync(ctx, defaults(agent, echo()), func(string) error { frames++; return nil })
	if _, err := sse.Wait(); err != nil || !sse.IsDone() {
		t.Fatal(err)
	}
	if streamed == 0 || asyncStreamed != streamed || policyStreamed != streamed || frames != streamed {
		t.Fatalf("events %d %d %d %d", streamed, asyncStreamed, policyStreamed, frames)
	}
}

// An asynchronous handler whose future is still pending is rejected by a blocking call (Rust's code) and awaited by an
// asynchronous call; a future already done is taken by both.
func TestAsyncHandlersInBlockingAndAsyncCalls(t *testing.T) {
	c, ctx := open(t), context.Background()
	_, err := c.Run(ctx, scriptedEcho(pendingEcho(20*time.Millisecond)))
	var rejected *ish.AsyncHandlerInSyncCallError
	if !errors.As(err, &rejected) || !errors.Is(err, ish.ErrAsyncHandlerInSyncCall) {
		t.Fatalf("blocking run with a pending handler: %v", err)
	}
	out, err := c.RunAsync(ctx, scriptedEcho(pendingEcho(20*time.Millisecond))).Wait()
	if err != nil || out.Content != "done" {
		t.Fatalf("async run: %v %v", out, err)
	}
	done := pendingEcho(0)
	done.ExecuteAsync = func(context.Context, map[string]any) *ish.Future[any] {
		f, resolve := ish.NewFuture[any]()
		resolve("echo:now", nil)
		return f
	}
	if _, err := c.Run(ctx, scriptedEcho(done)); err != nil {
		t.Fatalf("blocking run with a resolved future: %v", err)
	}
}

// Tools, workflows and subagents register one at a time or as lists, on the request and on the Agent; AddSubagent takes
// both subagent shapes (host with Execute, portable without).
func TestRegistrationAdders(t *testing.T) {
	var r ish.AgentRequest
	a, b := echoTool("a", &[]string{}, &sync.Mutex{}), echoTool("b", &[]string{}, &sync.Mutex{})
	host := ish.AgentSubagent{Name: "s", Execute: func(context.Context, map[string]any) (any, error) { return "s", nil }}
	portable := ish.AgentSubagent{Name: "p", Instructions: ptr("Help.")}
	r.AddTool(a).AddWorkflow(b).AddSubagent(host).AddSubagent(portable)
	r.AddTools([]ish.AgentTool{a}).AddWorkflows([]ish.AgentTool{b}).AddSubagents([]ish.AgentSubagent{host})
	if len(r.Tools) != 2 || len(r.Workflows) != 2 || len(r.Subagents) != 3 {
		t.Fatalf("request adders: %+v", r)
	}
	agent := ish.NewAgent(nil)
	agent.AddTool(a).AddTools([]ish.AgentTool{b}).AddWorkflow(b).AddWorkflows([]ish.AgentTool{a}).AddSubagent(portable).AddSubagents([]ish.AgentSubagent{host})
	if len(agent.Defaults.Tools) != 2 || len(agent.Defaults.Workflows) != 2 || len(agent.Defaults.Subagents) != 2 {
		t.Fatalf("agent adders: %+v", agent.Defaults)
	}
}

// The agent's registrations reach every run, before the run's own; the model sees the portable subagent's task tool.
func TestAgentDefaultsReachTheRun(t *testing.T) {
	c, ctx := open(t), context.Background()
	var seen []any
	agent := ish.NewAgent(c)
	agent.AddTools([]ish.AgentTool{echoTool("echo", &[]string{}, &sync.Mutex{})}).AddSubagent(ish.AgentSubagent{Name: "helper", Description: "Helps", Instructions: ptr("Help.")})
	agent.Defaults.Model = func(_ context.Context, r map[string]any) (map[string]any, error) {
		seen, _ = r["tools"].([]any)
		return modelReply("done"), nil
	}
	out, err := agent.Run(ctx, "go")
	if err != nil || out.Content != "done" || len(seen) != 2 {
		t.Fatalf("out=%v err=%v tools=%v", out, err, seen)
	}
}

// The asynchronous pull streams give the events (and SSE frames) of the blocking pull streams, then the result.
func TestAsyncPullStreams(t *testing.T) {
	c, ctx := open(t), context.Background()
	echo := func() ish.AgentRequest { return scriptedEcho(echoTool("echo", &[]string{}, &sync.Mutex{})) }
	pull := 0
	for range c.StreamEvents(ctx, echo()).All() {
		pull++
	}
	agent := ish.NewAgent(c)
	for name, s := range map[string]*ish.AsyncStream[map[string]any]{"client": c.StreamEventsAsync(ctx, echo()), "agent": agent.StreamEventsAsync(ctx, defaults(agent, echo()))} {
		n := 0
		for range s.Items() {
			n++
		}
		if out, err := s.Result().Wait(); err != nil || out.Content != "done" || n != pull {
			t.Fatalf("%s: %d/%d %v %v", name, n, pull, out, err)
		}
	}
	for name, s := range map[string]*ish.AsyncStream[string]{"client": c.StreamSSEEventsAsync(ctx, echo()), "agent": agent.StreamSSEEventsAsync(ctx, defaults(agent, echo()))} {
		n := 0
		for frame := range s.Items() {
			if len(frame) < 7 || frame[:7] != "event: " {
				t.Fatalf("%s frame %q", name, frame)
			}
			n++
		}
		if out, err := s.Result().Wait(); err != nil || out.Content != "done" || n != pull {
			t.Fatalf("%s sse: %d/%d %v %v", name, n, pull, out, err)
		}
	}
	early := c.StreamEventsAsync(ctx, echo())
	<-early.Items()
	if err := early.Close(); err != nil {
		t.Fatalf("an early close is not a failure: %v", err)
	}
}

// Policy forms on the Agent, with a synchronous and an asynchronous policy (a pending future is awaited by the
// asynchronous forms and rejected by the blocking ones).
func TestAgentPolicyFormsSyncAndAsync(t *testing.T) {
	c, ctx := open(t), context.Background()
	agent := ish.NewAgent(c)
	echo := func() ish.AgentRequest {
		r := scriptedEcho(echoTool("echo", &[]string{}, &sync.Mutex{}))
		r.Request.SanitizeLiteralArguments = ptr(true) // Rust consults the policy on the tool call's arguments
		return r
	}
	allow := func(map[string]any) (any, error) { return true, nil }
	allowLater := func(map[string]any) (any, error) {
		return ish.Go(func() (any, error) { time.Sleep(20 * time.Millisecond); return true, nil }), nil
	}
	if out, err := agent.RunWithPolicy(ctx, defaults(agent, echo()), allow); err != nil || out.Content != "done" {
		t.Fatalf("RunWithPolicy %v %v", out, err)
	}
	if out, err := agent.RunWithPolicyAsync(ctx, defaults(agent, echo()), allowLater).Wait(); err != nil || out.Content != "done" {
		t.Fatalf("RunWithPolicyAsync %v %v", out, err)
	}
	if out, err := agent.StreamWithPolicyAsync(ctx, defaults(agent, echo()), func(map[string]any) error { return nil }, allowLater).Wait(); err != nil || out.Content != "done" {
		t.Fatalf("StreamWithPolicyAsync %v %v", out, err)
	}
	_, err := agent.StreamWithPolicy(ctx, defaults(agent, echo()), func(map[string]any) error { return nil }, allowLater)
	if !errors.Is(err, ish.ErrAsyncHandlerInSyncCall) {
		t.Fatalf("blocking form with a pending policy: %v", err)
	}
}

// Every agent handler kind has an asynchronous form: awaited by RunAsync, rejected while pending by Run.
func TestAsyncHandlerKinds(t *testing.T) {
	c, ctx := open(t), context.Background()
	later := func(v any) *ish.Future[any] {
		return ish.Go(func() (any, error) { time.Sleep(20 * time.Millisecond); return v, nil })
	}
	kinds := map[string]func(*ish.AgentRequest){
		"model": func(r *ish.AgentRequest) {
			r.Model, r.Tools = nil, nil
			r.ModelAsync = func(context.Context, map[string]any) *ish.Future[map[string]any] {
				return ish.Go(func() (map[string]any, error) { time.Sleep(20 * time.Millisecond); return modelReply("done"), nil })
			}
		},
		"lifecycle": func(r *ish.AgentRequest) {
			r.LifecycleAsync = func(context.Context, map[string]any) *ish.Future[any] { return later(nil) }
		},
		"persistence": func(r *ish.AgentRequest) {
			r.Request.AgentName, r.Request.TraceId, r.Request.SessionId = ptr("keeper"), ptr("tr_go"), ptr("sess-1")
			r.Persistence = asyncPersistence{later: later}
		},
	}
	for kind, set := range kinds {
		r := scriptedEcho(echoTool("echo", &[]string{}, &sync.Mutex{}))
		set(&r)
		if out, err := c.RunAsync(ctx, r).Wait(); err != nil || out.Content != "done" {
			t.Fatalf("%s async: %v %v", kind, out, err)
		}
		r = scriptedEcho(echoTool("echo", &[]string{}, &sync.Mutex{}))
		set(&r)
		if _, err := c.Run(ctx, r); !errors.Is(err, ish.ErrAsyncHandlerInSyncCall) {
			t.Fatalf("%s blocking: %v", kind, err)
		}
	}
}

// Rust's speculative draft model is served on the host when DraftModel or DraftModelAsync is set.
func TestDraftModelRequestsTheHostDraft(t *testing.T) {
	c, ctx := open(t), context.Background()
	r := scriptedEcho(echoTool("echo", &[]string{}, &sync.Mutex{}))
	var drafts atomic.Int64
	r.DraftModelAsync = func(context.Context, map[string]any) *ish.Future[map[string]any] {
		drafts.Add(1)
		return ish.Go(func() (map[string]any, error) { return modelReply("done"), nil })
	}
	if out, err := c.RunAsync(ctx, r).Wait(); err != nil || out.Content != "done" {
		t.Fatalf("draft async: %v %v", out, err)
	}
	if drafts.Load() == 0 {
		t.Fatal("the host draft model was not called")
	}
}

type asyncPersistence struct{ later func(any) *ish.Future[any] }

func (p asyncPersistence) StartTraceAsync(context.Context, ish.HostPersistenceRequest) *ish.Future[any] {
	return p.later(nil)
}

// GetSessionHistoryAsync's failure fails the run (start_trace's is ignored, Rust's rule).
func (p asyncPersistence) GetSessionHistoryAsync(context.Context, ish.HostPersistenceRequest) *ish.Future[[]map[string]any] {
	return ish.Go(func() ([]map[string]any, error) { time.Sleep(20 * time.Millisecond); return []map[string]any{}, nil })
}

// Rust's blocking_call_in_async_context error is generated as a typed error.
func TestBlockingCallInAsyncContextIsTyped(t *testing.T) {
	c := open(t)
	_, err := c.HostBlockingCallInAsyncContext(ish.HostBlockingCallInAsyncContextRequest{Call: "Agent.run"})
	var typed *ish.BlockingCallInAsyncContextError
	if !errors.As(err, &typed) || typed.Call != "Agent.run" || !errors.Is(err, ish.ErrBlockingCallInAsyncContext) {
		t.Fatalf("err=%v", err)
	}
}

// defaults makes r the agent's Defaults and returns r's user prompt, the prompt of the agent call.
func defaults(a *ish.Agent, r ish.AgentRequest) string {
	a.Defaults = r
	if r.Request.UserPrompt == nil {
		return ""
	}
	return *r.Request.UserPrompt
}
