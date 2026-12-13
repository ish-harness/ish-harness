package tests

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/native"
)

// Tests of the SDK's agent-run adapter (ish/agent_gen.go): typed requests, tool and host-subagent dispatch,
// delegation, result encoding, policy engine binding, model cascade, transactional side effects and the ABI check.

func modelReply(content string, calls ...map[string]any) map[string]any {
	tc := []any{}
	for _, c := range calls {
		tc = append(tc, c)
	}
	m := map[string]any{"tool_calls": tc, "prompt_tokens": 1, "completion_tokens": 1}
	if content != "" {
		m["content"] = content
	}
	return m
}

func toolCall(id, name string, args map[string]any) map[string]any {
	return map[string]any{"id": id, "name": name, "arguments": args}
}

// toolMessages returns role=tool messages of a model request keyed by tool name.
func toolMessages(req map[string]any) map[string]string {
	out := map[string]string{}
	msgs, _ := req["messages"].([]any)
	for _, m := range msgs {
		mm, _ := m.(map[string]any)
		if mm["role"] == "tool" {
			out[mm["name"].(string)], _ = mm["content"].(string)
		}
	}
	return out
}

func objectTool(name string) ish.Tool {
	return ish.Tool{Name: name, Parameters: objectSchema()}
}

func TestAgentRunServesToolsAndHostSubagentsAndEncodesResults(t *testing.T) {
	c := open(t)
	var second map[string]any
	var subArgs map[string]any
	var toolCtxDelegation map[string]any
	turn := 0
	prompt := "go"
	reviewer, err := ish.NewHostSubagent("rev", "reviews", ish.HostSubagentFunc(func(ctx context.Context, task string, taskContext *string) (any, error) {
		subArgs = map[string]any{"subagent_name": "rev", "prompt": task, "delegation": ish.DelegationFromContext(ctx)}
		return []int{1, 2}, nil
	}), nil)
	if err != nil {
		t.Fatal(err)
	}
	req := ish.AgentRequest{
		UserPrompt: &prompt,
		Tools: []ish.Tool{
			{Name: "as_json", Parameters: objectSchema(), Execute: ish.ToolFunc(func(context.Context, map[string]any) (any, error) { return map[string]any{"k": 1}, nil })},
			{Name: "as_text", Parameters: objectSchema(), Execute: ish.ToolFunc(func(ctx context.Context, _ map[string]any) (any, error) {
				toolCtxDelegation = ish.DelegationFromContext(ctx)
				return "plain text", nil
			})},
			{Name: "fails", Parameters: objectSchema(), Execute: ish.ToolFunc(func(context.Context, map[string]any) (any, error) { return nil, errors.New("tool exploded") })},
		},
		ModelProvider: mapModel(func(_ context.Context, r map[string]any) (map[string]any, error) {
			turn++
			if turn == 1 {
				return modelReply("", toolCall("1", "as_json", map[string]any{}), toolCall("2", "as_text", map[string]any{}), toolCall("3", "fails", map[string]any{}),
					toolCall("4", "task", map[string]any{"subagent_name": "rev", "prompt": "check"})), nil
			}
			second = r
			return modelReply("done"), nil
		}),
	}
	req.AddSubagent(reviewer)
	res, err := c.Run(context.Background(), req)
	if err != nil || res.Content != "done" || res.ToolCallsCount != 4 {
		t.Fatalf("res=%+v err=%v", res, err)
	}
	msgs := toolMessages(second)
	if msgs["as_json"] != `{"k":1}` {
		t.Fatalf("a non-string result is JSON-encoded: %q", msgs["as_json"])
	}
	if msgs["as_text"] != "plain text" {
		t.Fatalf("a string result is passed through: %q", msgs["as_text"])
	}
	if !strings.Contains(msgs["fails"], "tool exploded") {
		t.Fatalf("a tool error reaches the model: %q", msgs["fails"])
	}
	if msgs["task"] != "[1,2]" {
		t.Fatalf("host subagent result: %q", msgs["task"])
	}
	deleg, _ := subArgs["delegation"].(map[string]any)
	if subArgs["subagent_name"] != "rev" || subArgs["prompt"] != "check" || num(t, deleg["depth"]) != 1 {
		t.Fatalf("host subagent arguments: %+v", subArgs)
	}
	if toolCtxDelegation != nil {
		t.Fatalf("ordinary tools carry no delegation: %+v", toolCtxDelegation)
	}
}

func TestSubagentDefinitionIsPortable(t *testing.T) {
	c := open(t)
	var tools []any
	helper, err := ish.NewSubagentDefinition("helper", map[string]any{"description": "Helps", "instructions": "Help."})
	if err != nil {
		t.Fatal(err)
	}
	request := ish.AgentRequest{
		UserPrompt: ptr("go"),
		ModelProvider: mapModel(func(_ context.Context, r map[string]any) (map[string]any, error) {
			tools, _ = r["tools"].([]any)
			return modelReply("x"), nil
		}),
	}
	request.AddSubagent(helper)
	out, err := c.Run(context.Background(), request)
	if err != nil || out.Content != "x" || len(tools) != 1 {
		t.Fatalf("out=%v err=%v tools=%v", out, err, tools)
	}
}

func TestAgentDelegationFromContextIsForwardedAndEnforcedByRust(t *testing.T) {
	c := open(t)
	if ish.DelegationFromContext(nil) != nil || ish.DelegationFromContext(context.Background()) != nil {
		t.Fatal("no delegation expected")
	}
	deep := map[string]any{"chain": []any{"a", "b", "c"}, "depth": 3, "max_depth": 3}
	ctx := ish.WithDelegation(context.Background(), deep)
	modelCalled := false
	_, err := c.Run(ctx, ish.AgentRequest{ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) {
		modelCalled = true
		return modelReply("x"), nil
	})})
	var e *ish.Error
	if !errors.As(err, &e) || modelCalled {
		t.Fatalf("Rust must refuse a run at the delegation limit before the model runs: err=%v modelCalled=%v", err, modelCalled)
	}
	// An explicit delegation in the request wins over the context's.
	_, err = c.Run(ctx, ish.AgentRequest{
		Delegation:    &ish.AgentRunRequestDelegation{Chain: []string{"a"}, Depth: 1},
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) { return modelReply("fine"), nil }),
	})
	if err != nil {
		t.Fatalf("explicit delegation must override the context: %v", err)
	}
}

func TestAgentNestedRunInsideHostSubagentInheritsDelegation(t *testing.T) {
	c := open(t)
	var nestedErr error
	turn := 0
	request := ish.AgentRequest{
		MaxDepth: ptr(int64(1)),
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) {
			turn++
			if turn == 1 {
				return modelReply("", toolCall("1", "task", map[string]any{"subagent_name": "rev", "prompt": "p"})), nil
			}
			return modelReply("ok"), nil
		}),
	}
	request.AddSubagent(hostSub(t, "rev", "d", func(ctx context.Context, _ string) (any, error) {
		_, nestedErr = c.Run(ctx, ish.AgentRequest{ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) { return modelReply("never"), nil })})
		return "outer done", nil
	}))
	_, err := c.Run(context.Background(), request)
	var e *ish.Error
	if err != nil || !errors.As(nestedErr, &e) {
		t.Fatalf("outer err=%v, the nested run must be refused by Rust through the forwarded delegation: %v", err, nestedErr)
	}
}

func TestAgentStreamDeliversEventsAndTypedResponse(t *testing.T) {
	c := open(t)
	var mu sync.Mutex
	events := 0
	res, err := c.StreamTo(context.Background(), ish.AgentRequest{
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) { return modelReply("streamed"), nil }),
	}, ish.EventFunc(func(ish.StreamEvent) error { mu.Lock(); events++; mu.Unlock(); return nil }))
	if err != nil || res.Content != "streamed" {
		t.Fatalf("res=%+v err=%v", res, err)
	}
	mu.Lock()
	defer mu.Unlock()
	if events == 0 {
		t.Fatal("no stream events")
	}
	// A nil handler is allowed.
	if _, err := c.StreamTo(context.Background(), ish.AgentRequest{
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) { return modelReply("x"), nil }),
	}, nil); err != nil {
		t.Fatal(err)
	}
	res, err = c.StreamTo(context.Background(), ish.AgentRequest{
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) { return modelReply("raw"), nil }),
	}, nil)
	if err != nil || res.Content != "raw" {
		t.Fatalf("res=%+v err=%v", res, err)
	}
}

func TestAgentModelLifecycleAndPolicyCallbackErrors(t *testing.T) {
	c := open(t)
	_, err := c.Run(context.Background(), ish.AgentRequest{
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) { return nil, errors.New("provider down") }),
	})
	if err == nil || !strings.Contains(err.Error(), "provider down") {
		t.Fatalf("host model failure: %v", err)
	}
	lifecycle := 0
	res, err := c.Run(context.Background(), ish.AgentRequest{
		Lifecycle:     func(context.Context, map[string]any) (any, bool, error) { lifecycle++; return nil, false, nil },
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) { return modelReply("ok"), nil }),
	})
	if err != nil || res.Content != "ok" || lifecycle == 0 {
		t.Fatalf("lifecycle=%d res=%+v err=%v", lifecycle, res, err)
	}
	_, err = c.Run(context.Background(), ish.AgentRequest{
		Lifecycle:     func(context.Context, map[string]any) (any, bool, error) { return nil, false, errors.New("hook failed") },
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) { return modelReply("ok"), nil }),
	})
	if err == nil {
		t.Fatal("a failing lifecycle hook must fail the run")
	}
}

func TestAgentRunCancellationThroughContext(t *testing.T) {
	c := open(t)
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	_, err := c.Run(ctx, ish.AgentRequest{ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) { return modelReply("late"), nil })})
	if err == nil {
		t.Fatal("a cancelled context must stop the run")
	}
}

func TestAgentRunWithoutCallbacksUsesPlainOperationAndRustValidates(t *testing.T) {
	c := open(t)
	// No model, tools or callbacks: the request goes to agent.run as is, and Rust (not the SDK) rejects it.
	_, err := c.Run(context.Background(), ish.AgentRequest{})
	var e *ish.Error
	if !errors.As(err, &e) {
		t.Fatalf("expected Rust's error, got %v", err)
	}
}

func TestAgentDuplicateToolNamesReachRust(t *testing.T) {
	c := open(t)
	exec := func(context.Context, map[string]any) (any, error) { return "x", nil }
	_, err := c.Run(context.Background(), ish.AgentRequest{
		Tools:         []ish.Tool{{Name: "lookup", Parameters: objectSchema(), Execute: ish.ToolFunc(exec)}, {Name: "lookup", Parameters: objectSchema(), Execute: ish.ToolFunc(exec)}},
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) { return modelReply("x"), nil }),
	})
	if err == nil || err.Error() != "Duplicate tool name: lookup" {
		t.Fatalf("Rust must see both tools: %v", err)
	}
}

func TestAgentOperationBackedToolKeepsItsOperationOnlyWithoutExecutor(t *testing.T) {
	c := open(t)
	op := "bm25.tokenize"
	var tools []any
	hostCalls, turn := 0, 0
	_, err := c.Run(context.Background(), ish.AgentRequest{
		Tools: []ish.Tool{
			{Name: "rust_tool", Operation: &op, Parameters: map[string]any{"type": "object"}},
			// The operation is dropped because Execute is set: the call must reach the host, not Rust's bm25.tokenize.
			{Name: "host_tool", Operation: &op, Parameters: map[string]any{"type": "object"},
				Execute: ish.ToolFunc(func(context.Context, map[string]any) (any, error) { hostCalls++; return "x", nil })},
		},
		ModelProvider: mapModel(func(_ context.Context, r map[string]any) (map[string]any, error) {
			turn++
			if turn == 1 {
				tools, _ = r["tools"].([]any)
				return modelReply("", toolCall("1", "host_tool", map[string]any{})), nil
			}
			return modelReply("ok"), nil
		}),
	})
	if err != nil || hostCalls != 1 {
		t.Fatalf("host executor calls=%d err=%v", hostCalls, err)
	}
	names := map[string]bool{}
	for _, tl := range tools {
		fn, _ := tl.(map[string]any)["function"].(map[string]any)
		names[fn["name"].(string)] = true
	}
	if !names["rust_tool"] || !names["host_tool"] {
		t.Fatalf("both tools are offered to the model: %v", names)
	}
}

func TestAgentContextBindingFillsHandleAndRustRejectsAStaleOne(t *testing.T) {
	c := open(t)
	store, err := ish.NewContextStore(c, ish.ContextCreateRequest{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	model := func(context.Context, map[string]any) (map[string]any, error) { return modelReply("ok"), nil }
	if _, err := c.Run(context.Background(), ish.AgentRequest{Context: store, ModelProvider: mapModel(model)}); err != nil {
		t.Fatalf("live context: %v", err)
	}
	if err := store.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := c.Run(context.Background(), ish.AgentRequest{Context: store, ModelProvider: mapModel(model)}); err == nil {
		t.Fatal("a closed context handle must be rejected by Rust")
	}
	// An explicit handle in the request is not overwritten by Context: the closed store is ignored.
	live, err := ish.NewContextStore(c, ish.ContextCreateRequest{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = live.Close() })
	if _, err := c.Run(context.Background(), ish.AgentRequest{Context: store, ContextHandle: &live.Handle, ModelProvider: mapModel(model)}); err != nil {
		t.Fatalf("explicit handle must win over Context: %v", err)
	}
}

func TestDataPlanePolicyEngineBinding(t *testing.T) {
	c := open(t)
	policy, err := ish.NewDataPlanePolicy(c, ish.DataPolicyCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = policy.Close() })
	asked := 0
	engine := func(req map[string]any) (any, error) {
		asked++
		if req["action"] == "sanitize" {
			p, _ := req["payload"].(string)
			return map[string]any{"allowed": true, "sanitized_payload": strings.ReplaceAll(p, "hunter2", "[X]")}, nil
		}
		return map[string]any{"allowed": true}, nil
	}
	if kept, err := policy.WithEngine(ish.PolicyDecisionFunc(engine)); err != nil || kept != policy {
		t.Fatalf("WithEngine must install the engine and return the policy: %v", err)
	}
	if _, err := policy.WithEngine(nil); err == nil {
		t.Fatal("WithEngine(nil) must fail")
	}
	var seen []string
	run := func(req ish.AgentRequest) {
		t.Helper()
		turn := 0
		req.SanitizeLiteralArguments = ptr(true)
		req.Tools = []ish.Tool{{Name: "echo", Parameters: map[string]any{"type": "object", "properties": map[string]any{"text": map[string]any{"type": "string"}}},
			Execute: ish.ToolFunc(func(_ context.Context, a map[string]any) (any, error) {
				s, _ := a["text"].(string)
				seen = append(seen, s)
				return "ok", nil
			})}}
		req.ModelProvider = mapModel(func(context.Context, map[string]any) (map[string]any, error) {
			turn++
			if turn == 1 {
				return modelReply("", toolCall("1", "echo", map[string]any{"text": "password=hunter2"})), nil
			}
			return modelReply("done"), nil
		})
		if _, err := c.Run(context.Background(), req); err != nil {
			t.Fatal(err)
		}
	}
	run(ish.AgentRequest{DataPolicyHandle: &policy.Handle, PolicyEngine: ish.PolicyDecisionFunc(engine)})
	if asked == 0 || len(seen) != 1 || strings.Contains(seen[0], "hunter2") {
		t.Fatalf("Rust must consult the policy engine: asked=%d seen=%q", asked, seen)
	}
	// An explicit PolicyEngine overrides the policy's engine.
	explicit := 0
	asked = 0
	run(ish.AgentRequest{DataPolicyHandle: &policy.Handle, PolicyEngine: ish.PolicyDecisionFunc(func(map[string]any) (any, error) { explicit++; return map[string]any{"allowed": true}, nil })})
	if explicit == 0 || asked != 0 {
		t.Fatalf("explicit=%d engine=%d", explicit, asked)
	}
	// A policy without an engine contributes nothing.
	plain, err := ish.NewDataPlanePolicy(c, ish.DataPolicyCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = plain.Close() })
	asked = 0
	run(ish.AgentRequest{DataPolicyHandle: &plain.Handle})
	if asked != 0 {
		t.Fatal("no engine, no callback")
	}
	// An engine failure fails the run.
	down := ish.PolicyDecisionFunc(func(map[string]any) (any, error) { return nil, errors.New("engine down") })
	failing, err := policy.WithEngine(down)
	if err != nil {
		t.Fatal(err)
	}
	turn := 0
	_, err = c.Run(context.Background(), ish.AgentRequest{DataPolicyHandle: &failing.Handle, PolicyEngine: down,
		Tools:                    []ish.Tool{{Name: "echo", Parameters: objectSchema(), Execute: ish.ToolFunc(func(context.Context, map[string]any) (any, error) { return "ok", nil })}},
		SanitizeLiteralArguments: ptr(true),
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) {
			turn++
			if turn == 1 {
				return modelReply("", toolCall("1", "echo", map[string]any{"text": "x"})), nil
			}
			return modelReply("done"), nil
		})})
	if err == nil {
		t.Fatal("a failing policy engine must fail the run")
	}
}

func TestAgentPolicyDecisionMayReturnABool(t *testing.T) {
	c := open(t)
	res, err := c.Run(context.Background(), ish.AgentRequest{
		PolicyEngine:  ish.PolicyDecisionFunc(func(map[string]any) (any, error) { return true, nil }),
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) { return modelReply("ok"), nil }),
	})
	if err != nil || res.Content != "ok" {
		t.Fatalf("res=%+v err=%v", res, err)
	}
}

func TestModelCascadeNormalizesThroughRust(t *testing.T) {
	open(t)
	provider := func(p ish.ModelConfigProvider, n string) ish.ModelConfig {
		return ish.ModelConfig{Provider: &p, Name: &n}
	}
	cascade, err := ish.NewModelCascade([]ish.ModelConfig{
		provider("openai_chat", "gpt-4o"), provider(ish.ModelConfigProviderAnthropic, "claude-x")})
	if err != nil || len(cascade.Providers) != 2 || cascade.Providers[1]["provider"] != "anthropic" || cascade.Providers[1]["model"] != "claude-x" {
		t.Fatalf("cascade=%+v err=%v", cascade, err)
	}
	model, err := cascade.ToModelConfig()
	if err != nil || len(model.Providers) != 2 || model.Providers[1].Model != "claude-x" {
		t.Fatalf("model=%+v err=%v", model, err)
	}
	if _, err := ish.NewModelCascade(nil); err == nil {
		t.Fatal("Rust rejects an empty cascade")
	}
}

func TestAgentFacadeDelegatesToClient(t *testing.T) {
	c := open(t)
	a := ish.NewAgent(c, ish.AgentRequest{})
	model := func(context.Context, map[string]any) (map[string]any, error) { return modelReply("via agent"), nil }
	res, err := a.Run(context.Background(), defaults(c, a, ish.AgentRequest{ModelProvider: mapModel(model)}))
	if err != nil || res.Content != "via agent" {
		t.Fatalf("res=%+v err=%v", res, err)
	}
	res, err = a.StreamTo(context.Background(), defaults(c, a, ish.AgentRequest{ModelProvider: mapModel(model)}), nil)
	if err != nil || res.Content != "via agent" {
		t.Fatalf("res=%+v err=%v", res, err)
	}
}

func TestTransactionalSideEffectTypedRunner(t *testing.T) {
	c := open(t)
	store := facAPersistence(t, c, filepath.Join(t.TempDir(), "side-effects.sqlite"))
	effects, err := ish.NewTransactionalSideEffect(store)
	if err != nil {
		t.Fatal(err)
	}
	ctx := context.Background()
	executions := 0
	req := ish.TransactionalSideEffectRunRequest{IntentId: "typed-stable", StepId: "step", IdempotencyKey: "typed-key", ToolName: "charge",
		Arguments: map[string]any{"amount": 7}, CapabilityTier: ish.TransactionalSideEffectRunRequestCapabilityTierStableIdempotency}
	execute := func(_ context.Context, input any) (any, error) {
		executions++
		return map[string]any{"charged": input.(map[string]any)["amount"]}, nil
	}
	for i := 0; i < 2; i++ {
		raw, err := effects.Execute(ctx, req, ish.ExecutorFunc(execute), nil)
		if err != nil || ptObject(t, *raw)["charged"] == nil {
			t.Fatalf("run %d: %v", i, err)
		}
	}
	if executions != 1 {
		t.Fatalf("Rust must replay the completed intent, executions=%d", executions)
	}

	seed := func(id string) ish.TransactionalSideEffectRunRequest {
		t.Helper()
		if _, err := store.SaveIntent(ish.PersistenceIntentSaveRequest{Intent: ish.SideEffectIntent{
			IntentId: id, StepId: "step", IdempotencyKey: id + "-key", ToolName: "transfer", ArgumentsJson: "{}",
			CapabilityTier: ptr(ish.SideEffectCapabilityTier("StatusLookup")), Status: ptr(ish.SideEffectStatus("PendingIntent"))}}); err != nil {
			t.Fatal(err)
		}
		if _, err := store.UpdateIntentStatus(ish.PersistenceIntentUpdateRequest{IntentId: &id, Status: ptr(ish.PersistenceIntentUpdateRequestStatus("CommittedIntent"))}); err != nil {
			t.Fatal(err)
		}
		return ish.TransactionalSideEffectRunRequest{IntentId: id, StepId: "step", IdempotencyKey: id + "-key", ToolName: "transfer",
			Arguments: map[string]any{}, CapabilityTier: ish.TransactionalSideEffectRunRequestCapabilityTierStatusLookup}
	}
	wrong := func(context.Context, any) (any, error) {
		t.Error("execute must not run")
		return "wrong", nil
	}
	raw, err := effects.Execute(ctx, seed("typed-found"), ish.ExecutorFunc(wrong), ish.ExecutorFunc(func(_ context.Context, input any) (any, error) {
		if key := input.(map[string]any)["idempotency_key"]; key != "typed-found-key" {
			t.Errorf("key=%v", key)
		}
		return map[string]any{"settled": true}, nil
	}))
	if err != nil || ptObject(t, *raw)["settled"] != true {
		t.Fatalf("status found: %v", err)
	}
	retried := 0
	raw, err = effects.Execute(ctx, seed("typed-miss"), ish.ExecutorFunc(func(context.Context, any) (any, error) {
		retried++
		return "string-result", nil
	}), ish.ExecutorFunc(func(context.Context, any) (any, error) { return nil, nil }))
	if err != nil || retried != 1 || string(*raw) != `"string-result"` {
		t.Fatalf("status miss: retried=%d %v", retried, err)
	}
	// A failing lookup leaves the intent for manual reconciliation and never executes.
	if _, err := effects.Execute(ctx, seed("typed-manual"), ish.ExecutorFunc(wrong), ish.ExecutorFunc(func(context.Context, any) (any, error) { return nil, errors.New("provider unavailable") })); err == nil {
		t.Fatal("expected manual reconciliation error")
	}
	intent, err := store.GetIntent(ish.PersistenceIntentGetRequest{IntentId: ptr("typed-manual")})
	if err != nil || intent == nil || intent.Status != "ManualReconciliationRequired" {
		t.Fatalf("intent=%+v err=%v", intent, err)
	}
	// StatusLookup tier without a lookup function: Rust refuses to execute.
	if _, err := effects.Execute(ctx, seed("typed-nolookup"), ish.ExecutorFunc(wrong), nil); err == nil {
		t.Fatal("a StatusLookup intent without a lookup must not execute")
	}
}

func TestTransactionalSideEffectErrorPaths(t *testing.T) {
	c := open(t)
	store := facAPersistence(t, c, filepath.Join(t.TempDir(), "se-errors.sqlite"))
	effects, err := ish.NewTransactionalSideEffect(store)
	if err != nil {
		t.Fatal(err)
	}
	req := ish.TransactionalSideEffectRunRequest{IntentId: "e1", StepId: "s", IdempotencyKey: "k", ToolName: "charge",
		CapabilityTier: ish.TransactionalSideEffectRunRequestCapabilityTierNeither}
	if _, err := effects.Execute(context.Background(), req, nil, nil); err == nil || err.Error() != "execute callback is required" {
		t.Fatalf("nil execute: %v", err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	called := false
	if _, err := effects.Execute(ctx, req, ish.ExecutorFunc(func(context.Context, any) (any, error) { called = true; return nil, nil }), nil); !errors.Is(err, context.Canceled) || called {
		t.Fatalf("cancelled context: err=%v called=%v", err, called)
	}
	req.IntentId, req.IdempotencyKey = "e2", "k2"
	if _, err := effects.Execute(context.Background(), req, ish.ExecutorFunc(func(context.Context, any) (any, error) { return nil, errors.New("declined") }), nil); err == nil || !strings.Contains(err.Error(), "declined") {
		t.Fatalf("execute error: %v", err)
	}
}

func TestOpenChecksTheAbiMinorVersion(t *testing.T) {
	var manifest struct {
		ABI struct {
			Major, Minor uint32
		} `json:"abi_version"`
	}
	raw, err := os.ReadFile("../../../sdks/c/abi/operations.json")
	if err != nil || json.Unmarshal(raw, &manifest) != nil {
		t.Fatalf("manifest: %v", err)
	}
	if native.ABIMajor != manifest.ABI.Major || native.ABIMinor != manifest.ABI.Minor {
		t.Fatalf("generated ABI %d.%d != manifest %d.%d", native.ABIMajor, native.ABIMinor, manifest.ABI.Major, manifest.ABI.Minor)
	}
	c := open(t)
	if v := c.ABIVersion(); v>>16 != native.ABIMajor || v&0xFFFF < native.ABIMinor {
		t.Fatalf("Open accepted ABI 0x%08X", v)
	}
}

func objectSchema() map[string]any { return map[string]any{"type": "object"} }

func TestAModelGivenByNameIsTheConfigurationRustResolves(t *testing.T) {
	c := open(t)
	model := ish.ModelConfigFromName("gpt-4o-mini")
	if model.Name == nil || *model.Name != "gpt-4o-mini" {
		t.Fatalf("model=%+v", model)
	}
	encoded, _ := json.Marshal(model)
	if string(encoded) != `{"name":"gpt-4o-mini"}` {
		t.Fatalf("encoded=%s", encoded)
	}
	out, err := c.Run(context.Background(), ish.AgentRequest{UserPrompt: ptr("go"), Model: model,
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) { return modelReply("named"), nil })})
	if err != nil || out.Content != "named" {
		t.Fatalf("out=%v err=%v", out, err)
	}
}

func TestADraftModelGivenByNameIsTheConfigurationRustResolves(t *testing.T) {
	c := open(t)
	reply := func(context.Context, map[string]any) (map[string]any, error) { return modelReply("named"), nil }
	for _, draft := range []*ish.ModelConfig{ish.ModelConfigFromName("small"), {Name: ptr("small")}} {
		out, err := c.Run(context.Background(), ish.AgentRequest{UserPrompt: ptr("go"), Model: ish.ModelConfigFromName("gpt-4o-mini"),
			SpeculativeDraftModel: draft, ModelProvider: mapModel(reply)})
		if err != nil || out.Content != "named" {
			t.Fatalf("out=%v err=%v", out, err)
		}
	}
	valid, err := c.AbiValidate(ish.AbiValidateRequest{Operation: "agent.run", Payload: map[string]any{"speculative_draft_model": "small"}})
	if err != nil || !valid.Valid {
		t.Fatalf("abi.validate: %+v %v", valid, err)
	}
}
