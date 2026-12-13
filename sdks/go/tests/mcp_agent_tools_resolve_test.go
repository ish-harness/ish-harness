package tests

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// mcp.transport.agent_tools: an MCP server's tools as agent.run tools that Rust calls itself, reachable from the
// transport handle; and persistence.resolve.

func mcpEchoServer(t *testing.T, calls *[]map[string]any, mu *sync.Mutex) *httptest.Server {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		raw, _ := io.ReadAll(r.Body)
		var req map[string]any
		_ = json.Unmarshal(raw, &req)
		w.Header().Set("content-type", "application/json")
		if req["id"] == nil {
			w.WriteHeader(http.StatusAccepted)
			return
		}
		var result any = map[string]any{}
		switch req["method"] {
		case "initialize":
			result = map[string]any{"protocolVersion": "2025-03-26", "capabilities": map[string]any{}, "serverInfo": map[string]any{"name": "s", "version": "1"}}
		case "tools/list":
			result = map[string]any{"tools": []any{map[string]any{"name": "echo", "description": "Echo a value", "inputSchema": map[string]any{"type": "object"}}}}
		case "tools/call":
			params, _ := req["params"].(map[string]any)
			mu.Lock()
			*calls = append(*calls, params)
			mu.Unlock()
			args, _ := json.Marshal(params["arguments"])
			result = map[string]any{"content": []any{map[string]any{"type": "text", "text": "echo:" + string(args)}}}
		}
		out, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": req["id"], "result": result})
		_, _ = w.Write(out)
	}))
	t.Cleanup(srv.Close)
	return srv
}

func TestMcpTransportAgentToolsRunInsideAgentRunWithoutHostCallback(t *testing.T) {
	c := open(t)
	var mu sync.Mutex
	var calls []map[string]any
	srv := mcpEchoServer(t, &calls, &mu)
	tr, _, err := handleOf(c)(c.McpTransportStartHttp(ish.McpTransportStartHttpRequest{Url: srv.URL, Timeout: ptr(5.0)}))
	if err != nil {
		t.Fatal(err)
	}
	defer tr.Close()
	listed, err := tr.c.McpTransportAgentTools(ish.McpTransportAgentToolsRequest{Handle: tr.ID})
	if err != nil || len(listed.Tools) != 1 {
		t.Fatalf("agent tools=%+v err=%v", listed, err)
	}
	d := listed.Tools[0]
	if d.Name != "echo" || d.Operation != "mcp.transport.call" || d.BasePayload["handle"] != tr.ID || d.ArgumentsField != "params.arguments" {
		t.Fatalf("descriptor=%+v", d)
	}
	// The descriptors go to agent.run as they are.
	raw, _ := json.Marshal(listed.Tools)
	var rawTools []ish.AgentRunRequestToolsItem
	if err := json.Unmarshal(raw, &rawTools); err != nil {
		t.Fatal(err)
	}
	tools, err := ish.ToolFromDescriptors(rawTools)
	if err != nil {
		t.Fatal(err)
	}
	turn := 0
	var seen string
	res, err := c.Run(context.Background(), ish.AgentRequest{
		UserPrompt: ptr("go"), Tools: tools,
		ModelProvider: mapModel(func(_ context.Context, req map[string]any) (map[string]any, error) {
			turn++
			if turn == 1 {
				return modelReply("", toolCall("m1", "echo", map[string]any{"x": 1})), nil
			}
			seen = toolMessages(req)["echo"]
			return modelReply("ok"), nil
		}),
	})
	if err != nil || res.Content != "ok" {
		t.Fatalf("res=%+v err=%v", res, err)
	}
	mu.Lock()
	defer mu.Unlock()
	if len(calls) != 1 || calls[0]["name"] != "echo" || !strings.Contains(seen, `echo:{"x":1}`) {
		t.Fatalf("calls=%v seen=%q", calls, seen)
	}
	if _, err := c.McpTransportAgentTools(ish.McpTransportAgentToolsRequest{Handle: "mcp_missing"}); err == nil {
		t.Fatal("an unknown handle must be refused by Rust")
	}
}

func TestPersistenceResolveCreatesReusesAndRefuses(t *testing.T) {
	c := open(t)
	path := filepath.Join(t.TempDir(), "ish.db")
	store, out, err := handleOf(c)(c.PersistenceResolve(ish.PersistenceResolveRequest{Path: &path}))
	if o := out.(*ish.PersistenceResolveResponse); err != nil || !o.Created || o.Memory || o.DbPath == nil || *o.DbPath != path || store.ID != o.Handle {
		t.Fatalf("resolve path: %+v err=%v", out, err)
	}
	defer store.Close()
	again, err := c.PersistenceResolve(ish.PersistenceResolveRequest{Handle: &store.ID})
	if err != nil || again.Created || again.Handle != store.ID {
		t.Fatalf("resolve handle: %+v err=%v", again, err)
	}
	if _, err := c.PersistenceResolve(ish.PersistenceResolveRequest{Path: ptr("postgres://db/ish")}); err == nil || !strings.Contains(err.Error(), "not implemented") {
		t.Fatalf("non-SQLite DSN: %v", err)
	}
}
