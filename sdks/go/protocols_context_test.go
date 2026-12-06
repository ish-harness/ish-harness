package ish

import (
	"context"
	"encoding/json"
	"testing"
)

func TestA2ARouterUsesRustForMessageAndEndpointState(t *testing.T) {
	client := testClient(t)
	router, err := NewA2ARouter(client, nil)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = router.Close() })
	if err := router.RegisterEndpoint("worker", func(_ context.Context, message A2AMessage) (any, error) {
		return map[string]any{"received": message["payload"]}, nil
	}); err != nil {
		t.Fatal(err)
	}
	message, err := router.CreateMessage("caller", "worker", "query", map[string]any{"task": "inspect"}, "corr-1")
	if err != nil {
		t.Fatal(err)
	}
	result, err := router.Send(context.Background(), message)
	if err != nil {
		t.Fatal(err)
	}
	if result.(map[string]any)["received"] == nil {
		t.Fatalf("unexpected result: %#v", result)
	}
	history, err := router.History(nil, nil)
	if err != nil || len(history) != 1 {
		t.Fatalf("history=%v err=%v", history, err)
	}
	removed, err := router.UnregisterEndpoint("worker")
	if err != nil || !removed {
		t.Fatalf("removed=%v err=%v", removed, err)
	}
}

func TestACPServerUsesRustForRPCPlanningAndSessionStatus(t *testing.T) {
	client := testClient(t)
	server, err := NewACPServer(client, func(_ context.Context, prompt string) (string, error) { return "answer: " + prompt, nil })
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = server.Close() })
	response, err := server.HandleRPC(context.Background(), `{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}`)
	if err != nil {
		t.Fatal(err)
	}
	if response["jsonrpc"] != "2.0" {
		t.Fatalf("unexpected response: %#v", response)
	}
	created, err := server.HandleRPC(context.Background(), `{"jsonrpc":"2.0","id":2,"method":"session/create","params":{}}`)
	if err != nil {
		t.Fatal(err)
	}
	var decoded map[string]any
	encoded, _ := json.Marshal(created)
	_ = json.Unmarshal(encoded, &decoded)
	sid := decoded["result"].(map[string]any)["sessionId"].(string)
	status, err := server.SessionStatus(sid)
	if err != nil || status != "ready" {
		t.Fatalf("status=%v err=%v", status, err)
	}
}

func TestContextHelpersAndApprovalHistoryDelegateToRust(t *testing.T) {
	client := testClient(t)
	compacted, err := ContextCompactor(client, []any{map[string]any{"role": "user", "content": "hello"}}, nil)
	if err != nil {
		t.Fatal(err)
	}
	if _, ok := compacted.([]any); !ok {
		t.Fatalf("expected Rust message list, got %T", compacted)
	}
	support, err := NewApprovalResumeSupport(client, "persistence_unused")
	if err != nil {
		t.Fatal(err)
	}
	result, err := support.History([]any{map[string]any{"role": "user", "content": "hello"}}, []any{}, nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	if result["history"] == nil {
		t.Fatalf("missing formatted history: %#v", result)
	}
}
