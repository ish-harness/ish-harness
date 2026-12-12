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
		Request: ish.AgentRunRequest{UserPrompt: ptr("hi"), ReasoningEffort: ptr("high")},
		Model: func(_ context.Context, request map[string]any) (map[string]any, error) {
			options, _ := request["options"].(map[string]any)
			seen = options["reasoning_effort"]
			return modelReply("ok"), nil
		},
	})
	if err != nil || seen != "high" {
		t.Fatalf("reasoning_effort=%v err=%v", seen, err)
	}
}

func echoTool(name string, calls *[]string, mu *sync.Mutex) ish.AgentTool {
	return ish.AgentTool{
		Descriptor: ish.AgentRunRequestToolsItem{Name: name, Description: ptr("d"),
			Parameters: map[string]any{"type": "object", "properties": map[string]any{"value": map[string]any{"type": "string"}}}},
		Execute: func(_ context.Context, args map[string]any) (any, error) {
			mu.Lock()
			*calls = append(*calls, name)
			mu.Unlock()
			return name + ":ok", nil
		},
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
		Request:   ish.AgentRunRequest{UserPrompt: ptr("go")},
		Tools:     []ish.AgentTool{echoTool("lookup", &calls, &mu)},
		Workflows: []ish.AgentTool{echoTool("publish", &calls, &mu)},
		Lifecycle: func(_ context.Context, request map[string]any) (any, bool, error) {
			if request["event"] == "after_tool" {
				lifecycle, _ := request["context"].(map[string]any)
				entities = append(entities, lifecycle["entity_type"])
			}
			return nil, false, nil
		},
		Model: func(_ context.Context, request map[string]any) (map[string]any, error) {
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
		},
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
		Request:   ish.AgentRunRequest{UserPrompt: ptr("go")},
		Tools:     []ish.AgentTool{echoTool("publish", &calls, &mu)},
		Workflows: []ish.AgentTool{echoTool("publish", &calls, &mu)},
		Model:     func(context.Context, map[string]any) (map[string]any, error) { return modelReply("x"), nil },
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
	agent := &ish.Agent{Client: c, PersistenceHandle: store.Handle}
	if claim, err := agent.GetResumeClaim("s1"); err != nil || claim != nil {
		t.Fatalf("claim before a resume: %+v %v", claim, err)
	}
	session, err := c.ApprovalResumeSessionBegin(ish.ApprovalResumeSessionBeginRequest{PersistenceHandle: store.Handle, SnapshotId: "s1"})
	if err != nil {
		t.Fatal(err)
	}
	_ = c.CloseHandle(session.Handle)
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
	if _, err := (&ish.Agent{Client: c}).GetResumeClaim("s1"); err == nil {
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
		Request: ish.AgentRunRequest{UserPrompt: ptr("go"), SanitizeLiteralArguments: ptr(true)},
		Tools: []ish.AgentTool{{
			Descriptor: ish.AgentRunRequestToolsItem{Name: "echo", Description: ptr("d"),
				Parameters: map[string]any{"type": "object", "properties": map[string]any{"value": map[string]any{"type": "string"}}}},
			Execute: func(_ context.Context, args map[string]any) (any, error) {
				argument = args["value"]
				return "echo:ok", nil
			},
		}},
		Model: func(context.Context, map[string]any) (map[string]any, error) {
			turn++
			if turn == 1 {
				return modelReply("", map[string]any{"id": "call_1", "name": "echo", "arguments": map[string]any{"value": "password=hunter2"}}), nil
			}
			return modelReply("done"), nil
		},
	}, func(event map[string]any) error {
		events = append(events, event["event_type"])
		return nil
	}, func(request map[string]any) (any, error) {
		if request["action"] == "sanitize" {
			payload, _ := request["payload"].(string)
			return map[string]any{"allowed": true, "sanitized_payload": strings.ReplaceAll(payload, "hunter2", "[REDACTED]")}, nil
		}
		return true, nil
	})
	if err != nil || out.Content != "done" || argument != "password=[REDACTED]" || len(events) == 0 {
		t.Fatalf("out=%+v err=%v argument=%v events=%v", out, err, argument, events)
	}
}

// The agent's PersistenceHandle applies to every run unless the run sets its own handle or host persistence.
func TestAgentPersistenceHandleAppliesToEveryRun(t *testing.T) {
	c := open(t)
	mode := ish.PersistenceCreateRequestModeMemory
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{Mode: &mode})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	model := func(context.Context, map[string]any) (map[string]any, error) { return modelReply("ok"), nil }
	agent := &ish.Agent{Client: c, PersistenceHandle: store.Handle}
	if _, err := agent.Run(context.Background(), defaults(agent, ish.AgentRequest{Request: ish.AgentRunRequest{UserPrompt: ptr("hi"), TraceId: ptr("tr_agent")}, Model: model})); err != nil {
		t.Fatal(err)
	}
	traces, err := store.ListTraces(ish.PersistenceTraceListRequest{})
	if err != nil || len(traces) != 1 {
		t.Fatalf("the agent's store must hold the run's trace: %+v %v", traces, err)
	}
	// A run's host persistence overrides the agent's handle (the two together are refused by Rust).
	req, _ := persistenceRequest(&recordingPersistence{})
	if _, err := agent.Run(context.Background(), defaults(agent, req)); err != nil {
		t.Fatalf("host persistence overrides the agent's handle: %v", err)
	}
}
