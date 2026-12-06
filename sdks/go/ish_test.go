package ish

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func testClient(t *testing.T) *IshClient {
	t.Helper()
	c, err := NewClient()
	if err != nil {
		t.Fatalf("NewClient failed: %v", err)
	}
	t.Cleanup(func() {
		_ = c.Close()
	})
	return c
}

func TestClientAndAbiSchema(t *testing.T) {
	c := testClient(t)
	if ver := c.AbiVersion(); (ver >> 16) != 1 {
		t.Fatalf("unexpected ABI version 0x%08X", ver)
	}
	schema, err := c.AbiSchema("")
	if err != nil {
		t.Fatalf("AbiSchema failed: %v", err)
	}
	if schema["abi_version"] == nil {
		t.Fatalf("expected abi_version in schema, got %v", schema)
	}
	val, err := c.AbiValidate("crypto.sha256", map[string]any{"text": "hello"})
	if err != nil {
		t.Fatalf("AbiValidate failed: %v", err)
	}
	if valid, _ := val["valid"].(bool); !valid {
		t.Fatalf("expected valid=true, got %v", val)
	}
}

func TestAgentRequestPlanningOwnsDuplicateToolValidation(t *testing.T) {
	c := testClient(t)
	_, err := c.prepareAgentRequest(AgentRunRequest{Tools: []AgentTool{
		{Name: "lookup", Parameters: map[string]any{"type": "object"}},
		{Name: "lookup", Parameters: map[string]any{"type": "object"}},
	}})
	if err == nil || err.Error() != "Duplicate tool name: lookup" {
		t.Fatalf("duplicate tool validation did not come from Rust planner: %v", err)
	}
}

func TestInvokeDelegatesEmptyOperationValidationToRust(t *testing.T) {
	c := testClient(t)
	_, err := c.InvokeRaw("  ", nil)
	if err == nil || err.Error() != "Unknown operation '  '" {
		t.Fatalf("empty operation should be rejected by the Rust dispatcher, got %v", err)
	}
}

func TestMcpTransportPreservesNonPositiveTimeout(t *testing.T) {
	client := testClient(t)
	t.Run("stdio", func(t *testing.T) {
		shell, err := exec.LookPath("sh")
		if err != nil {
			t.Skip("stdio fixture needs sh")
		}
		for _, timeout := range []float64{0, -1} {
			command := []string{shell, "-c", "read -r request && sleep 1"}
			transport, err := StartMcpStdioTransport(client, command, "", nil, timeout)
			if transport != nil {
				_ = transport.Close()
			}
			if err == nil || !strings.Contains(err.Error(), "MCP request timed out after 1ms") {
				t.Errorf("stdio timeout %v: expected Rust timeout error, got %v", timeout, err)
			}
		}
	})
	t.Run("http", func(t *testing.T) {
		server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			select {
			case <-r.Context().Done():
			case <-time.After(200 * time.Millisecond):
				w.WriteHeader(http.StatusServiceUnavailable)
			}
		}))
		defer server.Close()
		for _, timeout := range []float64{0, -1} {
			transport, err := StartMcpHTTPTransport(client, server.URL, nil, timeout)
			if transport != nil {
				_ = transport.Close()
			}
			if err == nil || !strings.Contains(err.Error(), "HTTP request failed:") {
				t.Errorf("HTTP timeout %v: expected Rust request timeout, got %v", timeout, err)
			}
		}
	})
}

func TestRemoteAgentLeavesURLAndTimeoutDefaultToRust(t *testing.T) {
	client := testClient(t)
	paths := make(chan string, 1)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		paths <- r.URL.Path
		_, _ = io.WriteString(w, `{"content":"done"}`)
	}))
	defer server.Close()

	url := server.URL + "/agent///"
	agent, err := NewRemoteAgent(client, url, nil)
	if err != nil {
		t.Fatal(err)
	}
	if agent.URL != url || agent.Timeout != 0 {
		t.Fatalf("NewRemoteAgent stored URL %q and timeout %v", agent.URL, agent.Timeout)
	}
	result, err := agent.Run("run")
	if err != nil || result["content"] != "done" {
		t.Fatalf("Run = %v, %v", result, err)
	}
	if path := <-paths; path != "/agent/run" {
		t.Fatalf("Rust sent request to %q, want /agent/run", path)
	}
}

func TestStandaloneSubagentOperationsAreAvailableInGo(t *testing.T) {
	client := testClient(t)
	schema, err := client.Invoke("subagent.task.schema", map[string]any{
		"standalone":     true,
		"host_subagents": []map[string]any{{"name": "reviewer", "return_direct": true}},
	})
	if err != nil {
		t.Fatal(err)
	}
	tool, _ := schema["tool"].(map[string]any)
	if tool["name"] != "reviewer" || tool["return_direct"] != true {
		t.Fatalf("unexpected standalone descriptor: %v", tool)
	}
	normalized, err := client.Invoke("subagent.task.normalize", map[string]any{
		"standalone": true,
		"arguments":  map[string]any{"task": "", "context": ""},
	})
	if err != nil || normalized["prompt"] != "" || normalized["context"] != "" {
		t.Fatalf("normalize = %v, %v", normalized, err)
	}
}

func TestAgentContainsModelAndToolCallbackPanics(t *testing.T) {
	c := testClient(t)
	modelRequest := AgentRunRequest{
		AgentName: "go-model-panic",
		ModelCallback: func(context.Context, map[string]any) (map[string]any, error) {
			panic("model callback boom")
		},
	}
	modelRequest.UserPrompt = StringPtr("trigger model")
	if _, err := c.Run(context.Background(), modelRequest); err == nil || !strings.Contains(err.Error(), "Go model callback panicked: model callback boom") {
		t.Fatalf("model callback panic did not become an SDK error: %v", err)
	}

	toolRequest := AgentRunRequest{
		AgentName: "go-tool-panic",
		Tools: []AgentTool{{
			Name: "explode", Description: "panic in host callback",
			Parameters: map[string]any{"type": "object", "properties": map[string]any{}},
			Execute:    func(context.Context, map[string]any) (any, error) { panic("tool callback boom") },
		}},
		ModelCallback: func(context.Context, map[string]any) (map[string]any, error) {
			return map[string]any{
				"tool_calls":    []any{map[string]any{"id": "panic-1", "name": "explode", "arguments": map[string]any{}}},
				"prompt_tokens": 1, "completion_tokens": 1,
			}, nil
		},
	}
	toolRequest.UserPrompt = StringPtr("trigger tool")
	if _, err := c.Run(context.Background(), toolRequest); err == nil || !strings.Contains(err.Error(), "Go tool callback panicked: tool callback boom") {
		t.Fatalf("tool callback panic did not become an SDK error: %v", err)
	}
}

func TestContextDocumentBM25AndScratchpad(t *testing.T) {
	c := testClient(t)
	dir := t.TempDir()
	cs, err := NewContextStore(c, dir)
	if err != nil {
		t.Fatalf("NewContextStore failed: %v", err)
	}
	defer cs.Close()

	rev, err := cs.Set("note", "# Guide\n\nQuartz ledger cipher.\n")
	if err != nil || rev != 1 {
		t.Fatalf("Set unexpected rev=%d err=%v", rev, err)
	}
	entry, exists, err := cs.Get("note")
	if err != nil || !exists || asString(entry["author"]) != "system" {
		t.Fatalf("Rust did not apply the default context author: entry=%+v exists=%t err=%v", entry, exists, err)
	}
	if ok, err := cs.Has("note"); err != nil || !ok {
		t.Fatalf("Has failed: ok=%v err=%v", ok, err)
	}
	searchOut, err := cs.SearchDocument("note", "quartz", 3)
	if err != nil || !strings.Contains(strings.ToLower(searchOut), "quartz") {
		t.Fatalf("SearchDocument failed: out=%q err=%v", searchOut, err)
	}

	bm, err := NewBM25Index(c, 1.2, 0.4)
	if err != nil {
		t.Fatalf("NewBM25Index failed: %v", err)
	}
	defer bm.Close()
	docID, err := bm.AddDocument("Aster rollback guide", map[string]any{"tag": "ops"})
	if err != nil || docID != 0 {
		t.Fatalf("BM25.AddDocument failed: id=%d err=%v", docID, err)
	}
	hits, err := bm.Search("rollback", 3)
	if err != nil || len(hits) == 0 || hits[0].DocumentID != 0 {
		t.Fatalf("BM25.Search failed: hits=%+v err=%v", hits, err)
	}
	if metadata, ok := hits[0].Metadata.(map[string]any); !ok || metadata["tag"] != "ops" {
		t.Fatalf("BM25 metadata was not returned from Rust: %#v", hits[0].Metadata)
	}

	sp, err := NewLwwScratchpad(c, "node-a")
	if err != nil {
		t.Fatalf("NewLwwScratchpad failed: %v", err)
	}
	defer sp.Close()
	if err := sp.Set("phase", 2, Float64Ptr(10)); err != nil {
		t.Fatalf("LwwScratchpad.Set failed: %v", err)
	}
	if val, err := sp.Get("phase"); err != nil || toInt64(val) != 2 {
		t.Fatalf("LwwScratchpad.Get failed: val=%v err=%v", val, err)
	}
}

func TestContextDeleteForwardsAllOptionalRevisionValuesToRust(t *testing.T) {
	c := testClient(t)
	store, err := NewContextStore(c, t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	if _, err := store.Set("entry", "value"); err != nil {
		t.Fatal(err)
	}
	if _, err := store.Delete("entry", 1, 2); err == nil || !strings.Contains(err.Error(), "expected_rev must be a non-negative integer") {
		t.Fatalf("multiple expected revisions should reach Rust scalar validation, got %v", err)
	}
}

func TestCycleDetectorForwardsAllOptionalActionsToRust(t *testing.T) {
	c := testClient(t)
	detector, err := NewCycleDetector(c, 2, 4)
	if err != nil {
		t.Fatal(err)
	}
	defer detector.Close()
	if _, err := detector.BeforeTool("lookup", map[string]any{"q": "same"}); err != nil {
		t.Fatal(err)
	}
	result, err := detector.BeforeTool("lookup", map[string]any{"q": "same"}, "warn", "raise")
	if err != nil {
		t.Fatal(err)
	}
	message, _ := result["message"].(string)
	if !strings.HasPrefix(message, "Infinite cycle detected:") {
		t.Fatalf("multiple actions should be forwarded as a non-scalar for Rust handling, got %q", message)
	}
}

func TestEventBusUsesRustOperations(t *testing.T) {
	c := testClient(t)
	if _, err := NewEventBus(c, nil, IntPtr(-1)); err == nil || !strings.Contains(err.Error(), "diagnostic_capacity must be a positive integer") {
		t.Fatalf("invalid diagnostic capacity was not rejected by Rust: %v", err)
	}
	if _, err := NewEventBus(c, nil, IntPtr(0)); err == nil || !strings.Contains(err.Error(), "diagnostic_capacity must be at least 1") {
		t.Fatalf("explicit zero diagnostic capacity was not rejected by Rust: %v", err)
	}
	bus, err := NewEventBus(c, nil, IntPtr(2))
	if err != nil {
		t.Fatalf("NewEventBus failed: %v", err)
	}
	defer bus.Close()

	pattern := "events.*"
	subscription, err := bus.Subscribe(&pattern)
	if err != nil {
		t.Fatalf("Subscribe failed: %v", err)
	}
	if _, err := bus.Publish("events.ok", map[string]any{"value": 1}, nil); err != nil {
		t.Fatalf("Publish failed: %v", err)
	}
	limit := 10
	if _, err := bus.Poll(subscription, &limit); err != nil {
		t.Fatalf("Poll failed: %v", err)
	}
	if _, err := bus.History(); err != nil {
		t.Fatalf("History failed: %v", err)
	}
	if _, err := bus.Unsubscribe(subscription); err != nil {
		t.Fatalf("Unsubscribe failed: %v", err)
	}
	if err := bus.ClearDeliveryFailures(); err != nil {
		t.Fatalf("ClearDeliveryFailures failed: %v", err)
	}
}

func TestObjectHostAndBlobTables(t *testing.T) {
	c := testClient(t)

	ot, err := NewObjectTable(c)
	if err != nil {
		t.Fatalf("NewObjectTable failed: %v", err)
	}
	defer ot.Close()
	objRef, err := ot.StoreText("hello object")
	if err != nil {
		t.Fatalf("ObjectTable.StoreText failed: %v", err)
	}
	if txt, err := ot.GetString(objRef); err != nil || txt == nil || *txt != "hello object" {
		t.Fatalf("ObjectTable.GetString failed: txt=%v err=%v", txt, err)
	}

	bt, err := NewBlobTable(c, t.TempDir(), nil)
	if err != nil {
		t.Fatalf("NewBlobTable failed: %v", err)
	}
	defer bt.Close()
	bData, err := bt.StoreText("hello blob", "text/plain", "hello.txt")
	if err != nil {
		t.Fatalf("BlobTable.StoreText failed: %v", err)
	}
	raw, err := bt.Resolve(bData.Reference)
	if err != nil || string(raw) != "hello blob" {
		t.Fatalf("BlobTable.Resolve failed: raw=%q err=%v", string(raw), err)
	}
}

func TestMemoryAgentsMdAndSkillCatalog(t *testing.T) {
	c := testClient(t)

	ms, err := NewMemoryStore(c, "team")
	if err != nil {
		t.Fatalf("NewMemoryStore failed: %v", err)
	}
	defer ms.Close()
	if err := ms.Store("k1", "Shared runbook", ""); err != nil {
		t.Fatalf("MemoryStore.Store failed: %v", err)
	}
	if got, err := ms.Get("k1", ""); err != nil || got == nil || *got != "Shared runbook" {
		t.Fatalf("MemoryStore.Get failed: got=%v err=%v", got, err)
	}

	mdPath := filepath.Join(t.TempDir(), "AGENTS.md")
	if err := os.WriteFile(mdPath, []byte("# Notes\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	amd, err := NewAgentsMdMemory(c, mdPath)
	if err != nil {
		t.Fatalf("NewAgentsMdMemory failed: %v", err)
	}
	defer amd.Close()
	if err := amd.Append("Always verify Go tests."); err != nil {
		t.Fatalf("AgentsMdMemory.Append failed: %v", err)
	}
	if loaded, err := amd.Load(); err != nil || !strings.Contains(loaded, "Always verify Go tests.") {
		t.Fatalf("AgentsMdMemory.Load unexpected: %q err=%v", loaded, err)
	}

	sc, err := NewSkillCatalog(c)
	if err != nil {
		t.Fatalf("NewSkillCatalog failed: %v", err)
	}
	defer sc.Close()
	if err := sc.Register("review", "Review code", "Check Go error handling"); err != nil {
		t.Fatalf("SkillCatalog.Register failed: %v", err)
	}
}

func TestMemoryStorePreservesExplicitEmptyDefaultScope(t *testing.T) {
	client := testClient(t)
	store, err := NewMemoryStore(client, "")
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	if err := store.Store("empty-scope", "content", ""); err != nil {
		t.Fatal(err)
	}
	results, err := store.Search("content", "")
	if err != nil {
		t.Fatal(err)
	}
	if len(results.Entries) != 1 || results.Entries[0].Scope != "" {
		t.Fatalf("explicit empty default scope was replaced by a Rust default: %+v", results.Entries)
	}
}

func TestSkillActivationFormatUsesRustDefault(t *testing.T) {
	client := testClient(t)
	catalog, err := NewSkillCatalog(client)
	if err != nil {
		t.Fatal(err)
	}
	defer catalog.Close()

	defaultResult, err := catalog.FormatActivation("review", "Review instructions", nil)
	if err != nil {
		t.Fatal(err)
	}
	if got, _ := defaultResult["prompt_block"].(string); got == "" || !strings.Contains(got, "Review instructions") {
		t.Fatalf("Rust default include_content=true was not applied: %#v", defaultResult)
	}

	disabledResult, err := catalog.FormatActivation("review", "Review instructions", map[string]any{"include_content": false})
	if err != nil {
		t.Fatal(err)
	}
	if got, _ := disabledResult["prompt_block"].(string); got != "" {
		t.Fatalf("explicit include_content=false was ignored: %#v", disabledResult)
	}
}

func TestListWorkflowsLeavesOmittedLimitToRust(t *testing.T) {
	request := persistenceWorkflowListRequest("wal_test", nil)
	if _, exists := request["limit"]; exists {
		t.Fatalf("omitted limit was selected by Go: %#v", request)
	}
	zero := uint64(0)
	request = persistenceWorkflowListRequest("wal_test", &zero)
	if got, exists := request["limit"]; !exists || got != uint64(0) {
		t.Fatalf("explicit zero limit was not preserved: %#v", request)
	}
}

func TestClosedMemoryStoreDelegatesHandleValidationToRust(t *testing.T) {
	client := testClient(t)
	store, err := NewMemoryStore(client, "team")
	if err != nil {
		t.Fatal(err)
	}
	if err := store.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := store.Get("key", ""); err == nil || !strings.Contains(err.Error(), "Invalid memory handle") {
		t.Fatalf("closed handle should be rejected by Rust, got %v", err)
	}
}

func TestPersistentContextAndMemoryStoresSurvivePersistenceReopen(t *testing.T) {
	c := testClient(t)
	dbPath := filepath.Join(t.TempDir(), "state.sqlite")
	persistence, err := NewPersistenceStore(c, dbPath, "DiskSync", nil, "")
	if err != nil {
		t.Fatalf("NewPersistenceStore failed: %v", err)
	}
	contextStore, err := NewContextStoreWithPersistence(c, "", persistence, "ctx-test")
	if err != nil {
		t.Fatalf("NewContextStoreWithPersistence failed: %v", err)
	}
	memoryStore, err := NewMemoryStoreWithPersistence(c, "team", persistence, "mem-test")
	if err != nil {
		t.Fatalf("NewMemoryStoreWithPersistence failed: %v", err)
	}
	if _, err := contextStore.Set("release", map[string]any{"version": "0.1.0"}); err != nil {
		t.Fatalf("durable ContextStore.Set failed: %v", err)
	}
	if err := memoryStore.Store("deployment", "staging uses region east", "ops"); err != nil {
		t.Fatalf("durable MemoryStore.Store failed: %v", err)
	}
	if err := contextStore.Close(); err != nil {
		t.Fatalf("ContextStore.Close failed: %v", err)
	}
	if err := memoryStore.Close(); err != nil {
		t.Fatalf("MemoryStore.Close failed: %v", err)
	}
	if err := persistence.Close(); err != nil {
		t.Fatalf("PersistenceStore.Close failed: %v", err)
	}

	persistence, err = NewPersistenceStore(c, dbPath, "DiskSync", nil, "")
	if err != nil {
		t.Fatalf("reopen PersistenceStore failed: %v", err)
	}
	defer persistence.Close()
	contextStore, err = NewContextStoreWithPersistence(c, "", persistence, "ctx-test")
	if err != nil {
		t.Fatalf("reopen ContextStore failed: %v", err)
	}
	defer contextStore.Close()
	memoryStore, err = NewMemoryStoreWithPersistence(c, "team", persistence, "mem-test")
	if err != nil {
		t.Fatalf("reopen MemoryStore failed: %v", err)
	}
	defer memoryStore.Close()

	entry, found, err := contextStore.Get("release")
	if err != nil || !found || entry["value"].(map[string]any)["version"] != "0.1.0" {
		t.Fatalf("persisted context entry mismatch: entry=%+v err=%v", entry, err)
	}
	value, err := memoryStore.Get("deployment", "ops")
	if err != nil || value == nil || *value != "staging uses region east" {
		t.Fatalf("persisted memory entry mismatch: value=%v err=%v", value, err)
	}
}

func TestPersistentStateConstructorsRequirePersistenceAndNamespace(t *testing.T) {
	c := testClient(t)
	if _, err := NewContextStoreWithPersistence(c, "", nil, "ctx"); err == nil || !strings.Contains(err.Error(), "provided together") {
		t.Fatalf("expected missing persistence error, got %v", err)
	}
	persistence, err := NewPersistenceStore(c, filepath.Join(t.TempDir(), "namespace.sqlite"), "DiskSync", nil, "")
	if err != nil {
		t.Fatal(err)
	}
	defer persistence.Close()
	if _, err := NewMemoryStoreWithPersistence(c, "team", persistence, "  "); err == nil || !strings.Contains(err.Error(), "namespace") {
		t.Fatalf("expected empty namespace error, got %v", err)
	}
}

func TestPersistenceAndRunnerCheckpointRustOperations(t *testing.T) {
	c := testClient(t)
	dbDir := t.TempDir()
	store, err := NewPersistenceStore(c, filepath.Join(dbDir, "p.sqlite"), "DiskSync", nil, "")
	if err != nil {
		t.Fatalf("NewPersistenceStore failed: %v", err)
	}
	defer store.Close()
	claim, err := store.ClaimIrreversibleIntent(SideEffectIntent{
		IntentID: "intent", StepID: "step", IdempotencyKey: "idem", ToolName: "charge",
		ArgumentsJSON: `{"amount":10}`, CapabilityTier: SideEffectTierNeither,
		Status: SideEffectStatusPendingIntent, CreatedAt: 1, UpdatedAt: 1,
	})
	if err != nil || !claim.Claimed {
		t.Fatalf("ClaimIrreversibleIntent failed: %+v err=%v", claim, err)
	}

	checkpoints, err := NewRunnerCheckpointStore(c, filepath.Join(dbDir, "cp.sqlite"))
	if err != nil {
		t.Fatalf("NewRunnerCheckpointStore failed: %v", err)
	}
	defer checkpoints.Close()
	if _, found, err := checkpoints.Get("missing"); err != nil || found {
		t.Fatalf("expected missing checkpoint false, got found=%v err=%v", found, err)
	}
}

func TestDurableWorkflowUsesRustDefaultPersistenceMode(t *testing.T) {
	client := testClient(t)
	workflow, err := NewDurableWorkflow(client, "rust-default-mode", "")
	if err != nil {
		t.Fatalf("NewDurableWorkflow with omitted path should use Rust's in-memory default: %v", err)
	}
	if err := workflow.Close(); err != nil {
		t.Fatal(err)
	}
}

func TestEvalProtocolsHttpServerMetricsAndHostModelAgent(t *testing.T) {
	c := testClient(t)

	eval := NewEvaluationClient(c)
	art, err := eval.BuildArtifact([]EvalArtifactCase{
		{ID: "c1", Input: "q", Observed: map[string]any{"content": "42", "duration_ms": 1, "total_tokens": 1, "total_cost_usd": 0}, Expected: map[string]any{"expected_output_contains": "42"}},
	})
	if err != nil || toInt64(art["aggregate"].(map[string]any)["passed"]) != 1 {
		t.Fatalf("BuildArtifact failed: %+v err=%v", art, err)
	}

	mcp := NewMcpServer(c, "go-test", "1.0.0", nil, []McpServerTool{
		{
			Name:        "add1",
			Description: "Add one",
			InputSchema: map[string]any{"type": "object", "properties": map[string]any{"v": map[string]any{"type": "integer"}}},
			Handler: func(ctx context.Context, args map[string]any) (any, error) {
				return toInt64(args["v"]) + 1, nil
			},
		},
	}, nil, nil, nil, nil)
	rpcResp, err := mcp.HandleRequest(context.Background(), map[string]any{
		"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": map[string]any{"name": "add1", "arguments": map[string]any{"v": 4}},
	})
	if err != nil {
		t.Fatalf("McpServer.HandleRequest failed: %v", err)
	}
	resBytes, _ := json.Marshal(rpcResp)
	if !strings.Contains(string(resBytes), "5") {
		t.Fatalf("unexpected MCP response: %s", string(resBytes))
	}
	binaryMcp := NewMcpServer(c, "go-test", "1.0.0", nil, nil, []McpServerResource{{
		URI: "file://binary", Name: "binary", MimeType: "application/octet-stream",
		Read: func(context.Context, string) (any, error) { return []byte{0, 127, 255, 10}, nil },
	}}, nil, nil, nil)
	binaryResponse, err := binaryMcp.HandleRequest(context.Background(), map[string]any{
		"jsonrpc": "2.0", "id": 2, "method": "resources/read", "params": map[string]any{"uri": "file://binary"},
	})
	result, resultOK := binaryResponse["result"].(map[string]any)
	contents, contentsOK := result["contents"].([]any)
	firstContent := map[string]any{}
	if contentsOK && len(contents) > 0 {
		firstContent, _ = contents[0].(map[string]any)
	}
	if err != nil || !resultOK || !contentsOK || firstContent["blob"] != "AH//Cg==" {
		t.Fatalf("Rust did not encode MCP resource bytes: response=%v err=%v", binaryResponse, err)
	}
	invalidMcp := NewMcpServer(c, "go-test", "1.0.0", nil, []McpServerTool{}, []McpServerResource{{
		URI: "file://invalid", Name: "invalid",
		Read: func(context.Context, string) (any, error) {
			return map[string]any{"contents": []any{map[string]any{"uri": "file://invalid", "text": 4}}}, nil
		},
	}}, nil, nil, nil)
	invalidResponse, err := invalidMcp.HandleRequest(context.Background(), map[string]any{
		"jsonrpc": "2.0", "id": 3, "method": "resources/read", "params": map[string]any{"uri": "file://invalid"},
	})
	invalidError, _ := invalidResponse["error"].(map[string]any)
	if err != nil || toInt64(invalidError["code"]) != -32603 || invalidError["message"] != "Resource read failed" {
		t.Fatalf("Rust did not normalize invalid MCP resource callback output: response=%v err=%v", invalidResponse, err)
	}

	metrics, err := NewMetrics(c)
	if err != nil {
		t.Fatalf("NewMetrics failed: %v", err)
	}
	defer metrics.Close()
	_ = metrics.RecordCall("model", Float64Ptr(12))
	if snap, err := metrics.Snapshot(); err != nil || toInt64(snap["calls"].(map[string]any)["model"]) != 1 {
		t.Fatalf("Metrics.Snapshot unexpected: %+v err=%v", snap, err)
	}

	calls := 0
	request := AgentRunRequest{
		AgentName:    "go-host-model",
		SystemPrompt: StringPtr("Use tools."),
		Tools: []AgentTool{
			{
				Name:        "double",
				Description: "Double a number",
				Parameters:  map[string]any{"type": "object", "properties": map[string]any{"n": map[string]any{"type": "integer"}}},
				Execute: func(ctx context.Context, args map[string]any) (any, error) {
					return toInt64(args["n"]) * 2, nil
				},
			},
		},
		Lifecycle: func(req map[string]any) (any, bool, error) {
			return nil, false, nil
		},
		ModelCallback: func(ctx context.Context, req map[string]any) (map[string]any, error) {
			calls++
			if calls == 1 {
				return map[string]any{
					"content": nil,
					"tool_calls": []any{
						map[string]any{"id": "c1", "name": "double", "arguments": map[string]any{"n": 21}},
					},
					"prompt_tokens": 1, "completion_tokens": 1,
				}, nil
			}
			return map[string]any{
				"content": "42", "tool_calls": []any{}, "prompt_tokens": 1, "completion_tokens": 1,
			}, nil
		},
	}
	request.UserPrompt = StringPtr("Compute 21*2")
	res, err := c.Run(context.Background(), request)
	if err != nil || res["content"] != "42" || toInt64(res["tool_calls_count"]) != 1 {
		t.Fatalf("Agent.Run with host model callback failed: res=%+v err=%v", res, err)
	}
}

func TestMcpServerPreservesRustDefinitionOrderForDuplicateNames(t *testing.T) {
	client := testClient(t)
	server := NewMcpServer(client, "go-order", "1", nil, []McpServerTool{
		{Name: "same", Handler: func(context.Context, map[string]any) (any, error) { return "first", nil }},
		{Name: "same", Handler: func(context.Context, map[string]any) (any, error) { return "second", nil }},
	}, nil, nil, nil, nil)
	response, err := server.HandleRequest(context.Background(), map[string]any{
		"jsonrpc": "2.0", "id": 1, "method": "tools/call",
		"params": map[string]any{"name": "same", "arguments": map[string]any{}},
	})
	if err != nil {
		t.Fatal(err)
	}
	encoded, err := json.Marshal(response)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(encoded), "first") || strings.Contains(string(encoded), "second") {
		t.Fatalf("MCP callback did not follow Rust's first matching descriptor: %s", encoded)
	}
}

func TestMcpProtocolOmitsNilParamsForRustDefaults(t *testing.T) {
	client := testClient(t)
	protocol := NewMcpProtocol(client)
	request, err := protocol.ClientRequest(1, "tools/list", nil, "", "", "")
	if err != nil {
		t.Fatal(err)
	}
	requestParams, ok := request["params"].(map[string]any)
	if !ok || requestParams["_meta"] == nil {
		t.Fatalf("nil request params should use Rust's default object and metadata, got %#v", request["params"])
	}
	notification, err := protocol.ClientNotification("notifications/initialized", nil)
	if err != nil {
		t.Fatal(err)
	}
	if params, ok := notification["params"].(map[string]any); !ok || len(params) != 0 {
		t.Fatalf("nil notification params should use Rust's default empty object, got %#v", notification["params"])
	}
}

func TestEvaluationArtifactsAreValidatedByRustWithoutCaseExtraction(t *testing.T) {
	client := testClient(t)
	evaluation := NewEvaluationClient(client)
	artifact, err := evaluation.BuildArtifact([]EvalArtifactCase{{
		ID:       "valid",
		Observed: map[string]any{"content": "ok", "history": []any{}},
		Expected: map[string]any{"expected_output_contains": "ok"},
	}})
	if err != nil {
		t.Fatalf("BuildArtifact failed: %v", err)
	}
	invalid := make(map[string]any, len(artifact))
	for key, value := range artifact {
		invalid[key] = value
	}
	invalid["artifact_version"] = 1
	if _, err := evaluation.Diff(invalid, artifact); err == nil {
		t.Fatal("Diff accepted an invalid complete artifact")
	}
	store, err := NewPersistenceStore(client, ":memory:", "Memory", nil, "")
	if err != nil {
		t.Fatalf("NewPersistenceStore failed: %v", err)
	}
	defer store.Close()
	if _, err := evaluation.SaveRun(store.Handle, "invalid-eval-run", invalid); err == nil {
		t.Fatal("SaveRun accepted an invalid complete artifact")
	}
	if _, err := evaluation.SaveClaimedRun(store.Handle, "invalid-claimed-run", invalid); err == nil {
		t.Fatal("SaveClaimedRun accepted an invalid complete artifact")
	}
}

func TestAsyncJobCallbackResultUsesRustTerminalTransitions(t *testing.T) {
	client := testClient(t)
	store, err := NewAsyncJobStore(client, "")
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()

	created, err := store.Launch("worker", "finish")
	if err != nil {
		t.Fatal(err)
	}
	jobID := asString(created["job_id"])
	if result, err := store.callbackResult(jobID, "done", nil, false); err != nil || result["status"] != "completed" {
		t.Fatalf("success callback transition failed: %v", err)
	}
	completed, found, err := store.Get(jobID)
	if err != nil || !found || completed["status"] != "completed" || completed["result"] != "done" {
		t.Fatalf("unexpected completed callback result: job=%v found=%t err=%v", completed, found, err)
	}
	if result, err := store.callbackResult(jobID, "late", nil, false); err != nil || result["updated"] != false {
		t.Fatalf("late callback should be ignored by Rust: %v", err)
	}
	completed, _, _ = store.Get(jobID)
	if completed["result"] != "done" {
		t.Fatalf("late callback overwrote terminal result: %v", completed)
	}

	cancelled, err := store.Launch("worker", "cancel")
	if err != nil {
		t.Fatal(err)
	}
	if result, err := store.callbackResult(asString(cancelled["job_id"]), "", nil, true); err != nil || result["status"] != "cancelled" {
		t.Fatalf("cancel callback transition failed: %v", err)
	}
	job, _, err := store.Get(asString(cancelled["job_id"]))
	if err != nil || job["status"] != "cancelled" {
		t.Fatalf("unexpected cancellation callback result: job=%v err=%v", job, err)
	}
}

func TestAsyncDelegationFleetUsesRustToolsAndSchedulesHostCallback(t *testing.T) {
	client := testClient(t)
	fleet, err := NewAsyncDelegationFleet(client, "")
	if err != nil {
		t.Fatal(err)
	}
	defer fleet.Close()
	called := make(chan string, 1)
	if err := fleet.RegisterSubagent("worker", func(_ context.Context, prompt string) (string, error) {
		called <- prompt
		return "finished", nil
	}); err != nil {
		t.Fatal(err)
	}
	tools, err := fleet.GetTools()
	if err != nil {
		t.Fatal(err)
	}
	if len(tools) != 6 || tools[0].Parameters == nil {
		t.Fatalf("expected six Rust-defined tools with schemas, got %#v", tools)
	}
	var launch AgentTool
	for _, tool := range tools {
		if tool.Name == "launch_subagent" {
			launch = tool
		}
	}
	if launch.Execute == nil {
		t.Fatal("Rust launch descriptor has no host adapter")
	}
	result, err := launch.Execute(context.Background(), map[string]any{
		"subagent_name": "worker", "prompt": "inspect this",
	})
	if err != nil || !strings.Contains(asString(result), "launched in background") {
		t.Fatalf("launch did not use Rust result: result=%v err=%v", result, err)
	}
	select {
	case prompt := <-called:
		if prompt != "inspect this" {
			t.Fatalf("callback prompt = %q", prompt)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("host callback was not scheduled")
	}
}
