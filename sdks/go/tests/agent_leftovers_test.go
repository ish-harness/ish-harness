package tests

import (
	"context"
	"strings"
	"sync"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// ReasoningEffort is the typed agent option Rust applies over the model's own reasoning_effort.
func TestReasoningEffortOverridesTheModelsValue(t *testing.T) {
	c := open(t)
	var seen any
	_, err := c.Run(context.Background(), ish.AgentRequest{
		UserPrompt: ptr("hi"), ReasoningEffort: ptr("high"),
		ModelProvider: mapModel(func(_ context.Context, request map[string]any) (map[string]any, error) {
			options, _ := request["options"].(map[string]any)
			seen = options["reasoning_effort"]
			return modelReply("ok"), nil
		}),
	})
	if err != nil || seen != "high" {
		t.Fatalf("reasoning_effort=%v err=%v", seen, err)
	}
}

func echoTool(name string, calls *[]string, mu *sync.Mutex) ish.Tool {
	return ish.Tool{
		Name: name, Description: ptr("d"),
		Parameters: map[string]any{"type": "object", "properties": map[string]any{"value": map[string]any{"type": "string"}}},
		Execute: ish.ToolFunc(func(_ context.Context, args map[string]any) (any, error) {
			mu.Lock()
			*calls = append(*calls, name)
			mu.Unlock()
			return name + ":ok", nil
		}),
	}
}

// Workflows are sent in wire workflows, listed after the tools, served by the host like tools, and observed by Rust's
// lifecycle with entity type "workflow"; a workflow may not share a tool's name.
func TestWorkflowsAreServedAsWorkflowTools(t *testing.T) {
	c := open(t)
	var mu sync.Mutex
	var calls []string
	var entities []any
	turn := 0
	var toolNames []string
	out, err := c.Run(context.Background(), ish.AgentRequest{
		UserPrompt: ptr("go"),
		Tools:      []ish.Tool{echoTool("lookup", &calls, &mu)},
		Workflows:  []ish.Tool{echoTool("publish", &calls, &mu)},
		Lifecycle: func(_ context.Context, request map[string]any) (any, bool, error) {
			if request["event"] == "after_tool" {
				lifecycle, _ := request["context"].(map[string]any)
				entities = append(entities, lifecycle["entity_type"])
			}
			return nil, false, nil
		},
		ModelProvider: mapModel(func(_ context.Context, request map[string]any) (map[string]any, error) {
			turn++
			if turn == 1 {
				for _, raw := range request["tools"].([]any) {
					tool := raw.(map[string]any)
					if fn, ok := tool["function"].(map[string]any); ok {
						toolNames = append(toolNames, fn["name"].(string))
					} else {
						toolNames = append(toolNames, tool["name"].(string))
					}
				}
				return modelReply("", map[string]any{"id": "call_1", "name": "publish", "arguments": map[string]any{"value": "x"}}), nil
			}
			return modelReply("published"), nil
		}),
	})
	if err != nil || out.Content != "published" {
		t.Fatalf("out=%+v err=%v", out, err)
	}
	if strings.Join(toolNames, ",") != "lookup,publish" || strings.Join(calls, ",") != "publish" {
		t.Fatalf("model tools %v, host calls %v", toolNames, calls)
	}
	if len(entities) != 1 || entities[0] != "workflow" {
		t.Fatalf("lifecycle entity types %v, want [workflow]", entities)
	}
	_, err = c.Run(context.Background(), ish.AgentRequest{
		UserPrompt:    ptr("go"),
		Tools:         []ish.Tool{echoTool("publish", &calls, &mu)},
		Workflows:     []ish.Tool{echoTool("publish", &calls, &mu)},
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) { return modelReply("x"), nil }),
	})
	if err == nil || err.Error() != "Duplicate tool name: publish" {
		t.Fatalf("duplicate name: %v", err)
	}
}

// GetResumeClaim and ReconcileResume call Rust's resume-claim operations on the agent's persistence handle.
func TestAgentResumeClaimAndReconcile(t *testing.T) {
	c := open(t)
	mode := ish.PersistenceCreateRequestModeMemory
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{Mode: &mode})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	if err := store.SaveSnapshot(ish.PersistenceSnapshotSaveRequest{SnapshotId: ptr("s1"), Payload: map[string]any{
		"snapshot_id": "s1", "trace_id": "tr", "status": "pending_approval", "step_index": 0, "history_json": "[]",
		"pending_actions_json": `[{"id":"call_1","name":"write","arguments":{}}]`}}); err != nil {
		t.Fatal(err)
	}
	agent := ish.NewAgent(c, ish.AgentRequest{PersistenceHandle: &store.Handle})
	if claim, err := agent.GetResumeClaim("s1"); err != nil || claim != nil {
		t.Fatalf("claim before a resume: %+v %v", claim, err)
	}
	session, err := c.ApprovalResumeSessionBegin(ish.ApprovalResumeSessionBeginRequest{PersistenceHandle: store.Handle, SnapshotId: "s1"})
	if err != nil {
		t.Fatal(err)
	}
	_, _ = c.HandleClose(ish.HandleCloseRequest{Handle: session.Handle})
	if claim, err := agent.GetResumeClaim("s1"); err != nil || claim == nil || claim.Status != "running" {
		t.Fatalf("claim during a stopped resume: %+v %v", claim, err)
	}
	if ok, err := agent.ReconcileResume("s1", "retry", true, ptr(true)); err != nil || !ok {
		t.Fatalf("reconcile: %v %v", ok, err)
	}
	if claim, err := agent.GetResumeClaim("s1"); err != nil || claim == nil || claim.Status != "retry_authorized" {
		t.Fatalf("claim after reconcile: %+v %v", claim, err)
	}
	if ok, err := agent.ReconcileResume("missing", "completed", true, nil); err != nil || ok {
		t.Fatalf("a missing snapshot is not reconciled: %v %v", ok, err)
	}
	if _, err := ish.NewAgent(c, ish.AgentRequest{}).GetResumeClaim("s1"); err == nil {
		t.Fatal("an agent without a persistence handle must surface Rust's handle error")
	}
}

// StreamWithPolicy streams the run with the policy answering Rust's policy-decision callback.
func TestStreamWithPolicySanitizesAToolArgument(t *testing.T) {
	c := open(t)
	var argument any
	turn := 0
	var events []any
	out, err := c.StreamWithPolicy(context.Background(), ish.AgentRequest{
		UserPrompt: ptr("go"), SanitizeLiteralArguments: ptr(true),
		Tools: []ish.Tool{{
			Name: "echo", Description: ptr("d"),
			Parameters: map[string]any{"type": "object", "properties": map[string]any{"value": map[string]any{"type": "string"}}},
			Execute: ish.ToolFunc(func(_ context.Context, args map[string]any) (any, error) {
				argument = args["value"]
				return "echo:ok", nil
			}),
		}},
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) {
			turn++
			if turn == 1 {
				return modelReply("", map[string]any{"id": "call_1", "name": "echo", "arguments": map[string]any{"value": "password=hunter2"}}), nil
			}
			return modelReply("done"), nil
		}),
	}, ish.EventFunc(func(event ish.StreamEvent) error {
		events = append(events, event.EventType)
		return nil
	}), ish.PolicyDecisionFunc(func(request map[string]any) (any, error) {
		if request["action"] == "sanitize" {
			payload, _ := request["payload"].(string)
			return map[string]any{"allowed": true, "sanitized_payload": strings.ReplaceAll(payload, "hunter2", "[REDACTED]")}, nil
		}
		return true, nil
	}))
	if err != nil || out.Content != "done" || argument != "password=[REDACTED]" || len(events) == 0 {
		t.Fatalf("out=%+v err=%v argument=%v events=%v", out, err, argument, events)
	}
}

// The agent request's persistence handle applies to every run of the agent.
func TestAgentPersistenceHandleAppliesToEveryRun(t *testing.T) {
	c := open(t)
	mode := ish.PersistenceCreateRequestModeMemory
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{Mode: &mode})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	model := func(context.Context, map[string]any) (map[string]any, error) { return modelReply("ok"), nil }
	agent := ish.NewAgent(c, ish.AgentRequest{PersistenceHandle: &store.Handle, TraceId: ptr("tr_agent"), ModelProvider: mapModel(model)})
	if _, err := agent.Run(context.Background(), "hi"); err != nil {
		t.Fatal(err)
	}
	traces, err := store.ListTraces(ish.PersistenceTraceListRequest{})
	if err != nil || len(traces) != 1 {
		t.Fatalf("the agent's store must hold the run's trace: %+v %v", traces, err)
	}
}
