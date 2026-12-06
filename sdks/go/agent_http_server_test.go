package ish

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestAgentHttpServerDelegatesHealthAndRoutePlansToRust(t *testing.T) {
	client := testClient(t)
	server, err := NewAgentHttpServer(client, HTTPAgentAdapter{
		Run: func(_ context.Context, _ string) (any, error) { return map[string]any{"content": "unused"}, nil },
	}, AgentHttpServerOptions{Host: "127.0.0.1", Port: 0})
	if err != nil {
		t.Fatal(err)
	}
	request := httptest.NewRequest("GET", "/health", nil)
	response := httptest.NewRecorder()
	server.ServeHTTP(response, request)
	if response.Code != 200 {
		t.Fatalf("status=%d body=%s", response.Code, response.Body.String())
	}
	if response.Body.String() != `{"status":"ok"}` {
		t.Fatalf("unexpected response body: %s", response.Body.String())
	}
}

func TestAgentHttpServerUsesRustApprovalResponsePlan(t *testing.T) {
	client := testClient(t)
	server, err := NewAgentHttpServer(client, HTTPAgentAdapter{
		Run: func(context.Context, string) (any, error) {
			return nil, &ApprovalRequiredError{
				SnapshotID: "snapshot-1",
				Reason:     "needs review",
				Action:     map[string]any{"name": "write_file", "arguments": map[string]any{}},
			}
		},
	}, AgentHttpServerOptions{Host: "127.0.0.1", Port: 0, PublicBaseURL: "https://agent.example"})
	if err != nil {
		t.Fatal(err)
	}
	request := httptest.NewRequest("POST", "/run", strings.NewReader(`{"prompt":"write"}`))
	response := httptest.NewRecorder()
	server.ServeHTTP(response, request)
	if response.Code != http.StatusAccepted {
		t.Fatalf("status=%d body=%s", response.Code, response.Body.String())
	}
	if !strings.Contains(response.Body.String(), "snapshot-1") || !strings.Contains(response.Body.String(), "https://agent.example") {
		t.Fatalf("approval response did not include planned data: %s", response.Body.String())
	}
}
