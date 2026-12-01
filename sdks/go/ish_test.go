package ish

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync/atomic"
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

func TestAsyncDelegationRegistrationUsesRustNameValidation(t *testing.T) {
	client := testClient(t)
	fleet, err := NewAsyncDelegationFleet(client, "")
	if err != nil {
		t.Fatal(err)
	}
	defer fleet.Close()
	err = fleet.RegisterSubagent("  ", func(context.Context, string) (string, error) {
		return "unused", nil
	})
	if err == nil || !strings.Contains(err.Error(), "subagent name must not be blank") {
		t.Fatalf("blank subagent registration did not return Rust validation: %v", err)
	}
}

func TestAsyncDelegationUnknownSubagentListsAvailableNamesInOrder(t *testing.T) {
	fleet, err := NewAsyncDelegationFleet(testClient(t), "")
	if err != nil {
		t.Fatal(err)
	}
	defer fleet.Close()
	for _, name := range []string{"writer", "researcher", "editor"} {
		if err := fleet.RegisterSubagent(name, func(context.Context, string) (string, error) {
			return "unused", nil
		}); err != nil {
			t.Fatal(err)
		}
	}
	const want = "Error: Unknown subagent 'reviewer'. Available: editor, researcher, writer"
	got, err := fleet.Launch("reviewer", "review")
	if err != nil || got != want {
		t.Fatalf("Launch = %q, %v; want %q", got, err, want)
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

func TestDataPlanePolicyCheckUsesRustPayloadLength(t *testing.T) {
	client := testClient(t)
	var requests []map[string]any
	policy, err := NewDataPlanePolicy(client, nil, "", false, false, nil, func(request map[string]any) (any, error) {
		requests = append(requests, request)
		return true, nil
	})
	if err != nil {
		t.Fatal(err)
	}
	defer policy.Close()

	for _, test := range []struct {
		payload string
		length  int
	}{
		{"é🙂", 6},
		{"", 0},
		// JSON encodes an invalid UTF-8 byte as the three-byte replacement character.
		{"\xff", 3},
	} {
		allowed, err := policy.Check("agent", "source", "target", test.payload)
		if err != nil || !allowed {
			t.Fatalf("Check(%q) = %t, %v", test.payload, allowed, err)
		}
		if got := requests[len(requests)-1]["payload_length"]; got != test.length {
			t.Errorf("Check(%q) sent payload_length = %v, want %d", test.payload, got, test.length)
		}
	}

	policy.client = &IshClient{closed: true}
	allowed, err := policy.Check("agent", "source", "target", "é🙂")
	policy.client = client
	if err != nil || allowed || len(requests) != 3 {
		t.Fatalf("expected a denied check without a callback on invoke failure, got %t, %v with %d callbacks", allowed, err, len(requests))
	}
}

func TestAgentContainsModelAndToolCallbackPanics(t *testing.T) {
	c := testClient(t)
	modelAgent := NewAgent(c, AgentRunRequest{
		AgentName: "go-model-panic",
		ModelCallback: func(context.Context, map[string]any) (map[string]any, error) {
			panic("model callback boom")
		},
	})
	if _, err := modelAgent.Run(context.Background(), "trigger model"); err == nil || !strings.Contains(err.Error(), "Go model callback panicked: model callback boom") {
		t.Fatalf("model callback panic did not become an SDK error: %v", err)
	}

	toolAgent := NewAgent(c, AgentRunRequest{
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
	})
	if _, err := toolAgent.Run(context.Background(), "trigger tool"); err == nil || !strings.Contains(err.Error(), "Go tool callback panicked: tool callback boom") {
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

	prog, err := NewProgressiveContext(cs, "note")
	if err != nil {
		t.Fatalf("NewProgressiveContext failed: %v", err)
	}
	progTools, err := prog.GetTools("tester")
	if err != nil || len(progTools) != 1 || progTools[0].Name != "blackboard" {
		t.Fatalf("ProgressiveContext.GetTools unexpected: tools=%+v err=%v", progTools, err)
	}

	idx, err := NewDocumentIndex(c, "# Spec\nAlpha beta gamma\n")
	if err != nil {
		t.Fatalf("NewDocumentIndex failed: %v", err)
	}
	defer idx.Close()
	if hit, err := idx.Search("Alpha", 2); err != nil || !strings.Contains(hit, "Alpha") {
		t.Fatalf("DocumentIndex.Search failed: hit=%q err=%v", hit, err)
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

func TestEventBusUsesRustCallbackPlanAndFailureFormatting(t *testing.T) {
	c := testClient(t)
	if _, err := NewEventBus(c, nil, -1); err == nil || !strings.Contains(err.Error(), "diagnostic_capacity must be a positive integer") {
		t.Fatalf("invalid diagnostic capacity was not rejected by Rust: %v", err)
	}
	bus, err := NewEventBus(c, nil, 2)
	if err != nil {
		t.Fatalf("NewEventBus failed: %v", err)
	}
	defer bus.Close()

	var calls int
	handler := func(EventBusEvent) error {
		calls++
		return nil
	}
	patternA := "callbacks.*"
	patternB := "callbacks.ok"
	removeA, err := bus.SubscribeCallbackID(&patternA, "shared-handler", handler)
	if err != nil {
		t.Fatalf("first SubscribeCallbackID failed: %v", err)
	}
	removeB, err := bus.SubscribeCallbackID(&patternB, "shared-handler", handler)
	if err != nil {
		t.Fatalf("second SubscribeCallbackID failed: %v", err)
	}
	if _, err := bus.Publish("callbacks.ok", map[string]any{"value": 1}, nil); err != nil {
		t.Fatalf("Publish failed: %v", err)
	}
	if calls != 1 {
		t.Fatalf("Rust callback plan should deduplicate by callback ID; got %d calls", calls)
	}
	removeA()
	if _, err := bus.Publish("callbacks.ok", map[string]any{"value": 2}, nil); err != nil {
		t.Fatalf("Publish after unregister failed: %v", err)
	}
	if calls != 2 {
		t.Fatalf("remaining Rust registration was not dispatched; got %d calls", calls)
	}
	removeB()

	failingPattern := "callbacks.fail"
	removeFailure, err := bus.SubscribeCallback(&failingPattern, func(EventBusEvent) error {
		return errors.New("expected callback failure")
	})
	if err != nil {
		t.Fatalf("SubscribeCallback failed: %v", err)
	}
	defer removeFailure()
	if _, err := bus.Publish("callbacks.fail", map[string]any{"value": 3}, nil); err != nil {
		t.Fatalf("Publish with failing callback failed: %v", err)
	}
	failures := bus.DeliveryFailures()
	if len(failures) != 1 || failures[0].Topic != "callbacks.fail" || failures[0].ErrorType != "CallbackError" {
		t.Fatalf("Rust callback failure record was not canonical: %+v", failures)
	}
}

func TestObjectHostAndBlobTables(t *testing.T) {
	c := testClient(t)

	ht := NewHostObjectTable()
	ref := ht.Store("secret-host-obj", "")
	if !strings.HasPrefix(ref, "$REF:") || !ht.Contains(ref) || ht.Get(ref, nil) != "secret-host-obj" {
		t.Fatalf("HostObjectTable lookup failed for %s", ref)
	}
	if !ht.Delete(ref) || ht.Count() != 0 {
		t.Fatalf("HostObjectTable delete failed")
	}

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
	if !IsBlobHandle(bData.Reference) {
		t.Fatalf("expected $BLOB: handle, got %s", bData.Reference)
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
	bound, err := sc.BindTool(AgentTool{Name: "inspect"}, "review")
	if err != nil || bound.RequiresSkill != "review" {
		t.Fatalf("BindTool failed: %+v err=%v", bound, err)
	}
	attached, err := sc.AttachToAgent(AgentRunRequest{AgentName: "dev"}, IntPtr(1))
	if err != nil || attached.SkillCatalogHandle == "" || len(attached.Tools) == 0 {
		t.Fatalf("AttachToAgent failed: %+v err=%v", attached, err)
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

func TestPersistenceCheckpointAndDurableWorkflow(t *testing.T) {
	c := testClient(t)
	dbDir := t.TempDir()

	ps, err := NewPersistenceStore(c, filepath.Join(dbDir, "p.sqlite"), "DiskSync", nil, "")
	if err != nil {
		t.Fatalf("NewPersistenceStore failed: %v", err)
	}
	defer ps.Close()
	claim, err := ps.ClaimIrreversibleIntent(SideEffectIntent{
		IntentID:       "int-1",
		StepID:         "step-1",
		IdempotencyKey: "idem-1",
		ToolName:       "charge",
		ArgumentsJSON:  `{"amount":10}`,
		CapabilityTier: SideEffectTierNeither,
		Status:         SideEffectStatusPendingIntent,
		CreatedAt:      1,
		UpdatedAt:      1,
	})
	if err != nil || !claim.Claimed {
		t.Fatalf("ClaimIrreversibleIntent failed: %+v err=%v", claim, err)
	}

	cp, err := NewRunnerCheckpointStore(c, filepath.Join(dbDir, "cp.sqlite"))
	if err != nil {
		t.Fatalf("NewRunnerCheckpointStore failed: %v", err)
	}
	defer cp.Close()
	if _, found, err := cp.Get("missing"); err != nil || found {
		t.Fatalf("expected missing checkpoint false, got found=%v err=%v", found, err)
	}

	wf, err := NewDurableWorkflow(c, "wf-go-1", filepath.Join(dbDir, "wf.sqlite"))
	if err != nil {
		t.Fatalf("NewDurableWorkflow failed: %v", err)
	}
	defer wf.Close()
	_, err = wf.RunHostStep(context.Background(), "approve", map[string]any{"id": 1}, func(ctx context.Context, input any) (any, error) {
		return map[string]any{"approved": true}, nil
	}, HostDurableStepOptions{StepKey: "k-approve", RequiresApproval: true})
	var appErr *WorkflowStepApprovalRequiredError
	if !errors.As(err, &appErr) {
		t.Fatalf("expected WorkflowStepApprovalRequiredError, got %v", err)
	}
	if err := wf.Approve(appErr.SnapshotID); err != nil {
		t.Fatalf("Workflow.Approve failed: %v", err)
	}
	out, err := wf.RunHostStep(context.Background(), "approve", map[string]any{"id": 1}, func(ctx context.Context, input any) (any, error) {
		return map[string]any{"approved": true}, nil
	}, HostDurableStepOptions{StepKey: "k-approve", RequiresApproval: true})
	if err != nil {
		t.Fatalf("resumed RunHostStep failed: %v", err)
	}
	if m, ok := out.(map[string]any); !ok || m["approved"] != true {
		t.Fatalf("unexpected resumed workflow output: %v", out)
	}
}

func TestDurableWorkflowUsesRustDefaultPersistenceMode(t *testing.T) {
	client := testClient(t)
	workflow, err := NewDurableWorkflow(client, "rust-default-mode")
	if err != nil {
		t.Fatalf("NewDurableWorkflow with omitted path should use Rust's in-memory default: %v", err)
	}
	if err := workflow.Close(); err != nil {
		t.Fatal(err)
	}
}

func TestDurableWorkflowSharesImplicitPositionsAcrossStepTypes(t *testing.T) {
	client := testClient(t)
	store, err := NewPersistenceStore(client, "", "Memory", nil, "")
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	input := map[string]any{"text": "same input"}
	var calls atomic.Int32
	execute := func(_ context.Context, _ any) (any, error) {
		return calls.Add(1), nil
	}
	run := func() {
		workflow, err := NewDurableWorkflowWithStore(client, "implicit-positions", store)
		if err != nil {
			t.Fatal(err)
		}
		defer workflow.Close()
		if _, err := workflow.RunStep("hash", "crypto.sha256", input, nil, "", nil, nil, nil, nil, nil); err != nil {
			t.Fatal(err)
		}
		explicitPosition := 8
		if _, err := workflow.RunHostStep(context.Background(), "hash", input, execute, HostDurableStepOptions{Position: &explicitPosition}); err != nil {
			t.Fatal(err)
		}
		if _, err := workflow.RunHostStep(context.Background(), "hash", input, execute, HostDurableStepOptions{}); err != nil {
			t.Fatal(err)
		}
		steps, err := workflow.Steps()
		if err != nil {
			t.Fatal(err)
		}
		keys := map[string]bool{}
		positions := map[string]bool{}
		for _, step := range steps {
			key := asString(step["step_key"])
			keys[key] = true
			prefix, _, _ := strings.Cut(key, ":")
			positions[prefix] = true
		}
		if len(keys) != 3 || len(positions) != 3 {
			t.Fatalf("expected three unique keys and positions, got keys=%v positions=%v", keys, positions)
		}
	}
	run()
	run()
	if calls.Load() != 2 {
		t.Fatalf("expected two host callbacks across initial run and replay, got %d", calls.Load())
	}

	concurrent, err := NewDurableWorkflowWithStore(client, "concurrent-positions", store)
	if err != nil {
		t.Fatal(err)
	}
	defer concurrent.Close()
	results := make(chan error, 4)
	for i := 0; i < cap(results); i++ {
		go func() {
			_, err := concurrent.RunHostStep(context.Background(), "hash", input, execute, HostDurableStepOptions{})
			results <- err
		}()
	}
	for i := 0; i < cap(results); i++ {
		if err := <-results; err != nil {
			t.Error(err)
		}
	}
	steps, err := concurrent.Steps()
	positions := map[string]bool{}
	for _, step := range steps {
		prefix, _, _ := strings.Cut(asString(step["step_key"]), ":")
		positions[prefix] = true
	}
	if err != nil || len(positions) != 4 || calls.Load() != 6 {
		t.Fatalf("concurrent steps did not get four unique positions: steps=%v positions=%v calls=%d err=%v", steps, positions, calls.Load(), err)
	}
	handle := concurrent.positionsHandle
	if err := concurrent.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := client.Invoke("workflow.positions.next", map[string]any{"handle": handle, "step_name": "hash"}); err == nil {
		t.Fatal("workflow close did not release the positions handle")
	}
}

func TestHostDurableStepCanPassZeroBackoffToRust(t *testing.T) {
	client := testClient(t)
	dir := t.TempDir()
	wf, err := NewDurableWorkflow(client, "zero-backoff", filepath.Join(dir, "workflow.sqlite"))
	if err != nil {
		t.Fatal(err)
	}
	defer wf.Close()
	attempts := 0
	_, err = wf.RunHostStep(context.Background(), "retry", map[string]any{"value": 1}, func(context.Context, any) (any, error) {
		attempts++
		if attempts == 1 {
			return nil, errors.New("retry")
		}
		return "done", nil
	}, HostDurableStepOptions{
		StepKey: "retry-key", Retries: 1,
		BackoffSecondsSet: true, BackoffFactorSet: true,
	})
	if err != nil {
		t.Fatalf("RunHostStep with zero backoff failed: %v", err)
	}
	if attempts != 2 {
		t.Fatalf("expected two callback attempts, got %d", attempts)
	}
}

func TestSecuritySandboxEventBusAndMailbox(t *testing.T) {
	c := testClient(t)

	pm, err := NewPermissionsManager(c, []PermissionRule{{Paths: []string{"/safe/*"}, Operations: []string{"read"}, Mode: "allow"}}, "deny")
	if err != nil {
		t.Fatalf("NewPermissionsManager failed: %v", err)
	}
	defer pm.Close()
	if ok, err := pm.Check("read", "/safe/a"); err != nil || !ok {
		t.Fatalf("PermissionsManager.Check failed: ok=%v err=%v", ok, err)
	}

	dp, err := NewDataPlanePolicy(c, nil, "allow", true, true, nil, nil)
	if err != nil {
		t.Fatalf("NewDataPlanePolicy failed: %v", err)
	}
	defer dp.Close()
	if sanitized, err := dp.Sanitize("password=hunter2", "", "", ""); err != nil || strings.Contains(sanitized, "hunter2") {
		t.Fatalf("DataPlanePolicy.Sanitize failed: %q err=%v", sanitized, err)
	}

	sm, err := NewSecretMasker(c, []string{"top-secret-xyz"}, "s1", "t1", 60)
	if err != nil {
		t.Fatalf("NewSecretMasker failed: %v", err)
	}
	defer sm.Close()
	masked, err := sm.Mask("key=top-secret-xyz", "test")
	if err != nil || strings.Contains(masked, "top-secret-xyz") {
		t.Fatalf("SecretMasker.Mask failed: %q err=%v", masked, err)
	}
	defaultToken, err := sm.Register("default-provenance-secret", "")
	if err != nil {
		t.Fatalf("SecretMasker.Register default provenance failed: %v", err)
	}
	if resolved, err := sm.ResolveSecretReference(defaultToken, "", "", "", ""); err != nil || resolved != "default-provenance-secret" {
		t.Fatalf("SecretMasker.ResolveSecretReference Rust defaults failed: %q err=%v", resolved, err)
	}

	gc, err := NewGuardrailChecker(c, []string{"rm -rf"}, []string{"SECRET"})
	if err != nil {
		t.Fatalf("NewGuardrailChecker failed: %v", err)
	}
	defer gc.Close()
	if safe, err := gc.Check("safe"); err != nil || safe != nil {
		t.Fatalf("GuardrailChecker.Check safe unexpected: safe=%v err=%v", safe, err)
	}
	if violation, err := gc.Check("rm -rf /tmp"); err != nil || violation == nil || asString(violation["type"]) != "PermissionError" {
		t.Fatalf("GuardrailChecker.Check violation unexpected: violation=%v err=%v", violation, err)
	}

	sb, err := NewSandbox(c, t.TempDir())
	if err != nil {
		t.Fatalf("NewSandbox failed: %v", err)
	}
	defer sb.Close()
	if _, err := sb.WriteFile("hello.txt", "world\n"); err != nil {
		t.Fatalf("Sandbox.WriteFile failed: %v", err)
	}
	if content, err := sb.ReadFile("hello.txt", 1, 10); err != nil || !strings.Contains(content, "world") {
		t.Fatalf("Sandbox.ReadFile failed: %q err=%v", content, err)
	}

	eb, err := NewEventBus(c, nil, 8)
	if err != nil {
		t.Fatalf("NewEventBus failed: %v", err)
	}
	defer eb.Close()
	seen := ""
	unsub, err := eb.SubscribeCallback(StringPtr("go.*"), func(ev EventBusEvent) error {
		seen = ev.Topic
		return nil
	})
	if err != nil {
		t.Fatalf("EventBus.SubscribeCallback failed: %v", err)
	}
	defer unsub()
	if _, err := eb.Publish("go.test", map[string]any{"ok": true}, nil); err != nil {
		t.Fatalf("EventBus.Publish failed: %v", err)
	}
	if seen != "go.test" {
		t.Fatalf("expected callback to receive go.test, got %q", seen)
	}

	mb, err := NewBoundedMailbox(c, IntPtr(2), nil, nil, nil, "DropOldest", "tenant-go")
	if err != nil {
		t.Fatalf("NewBoundedMailbox failed: %v", err)
	}
	defer mb.Close()
	if _, err := mb.Send("t", map[string]any{"x": 1}, "ControlPlane"); err != nil {
		t.Fatalf("BoundedMailbox.Send failed: %v", err)
	}
	if msg, ok, err := mb.Pop(); err != nil || !ok || msg == nil {
		t.Fatalf("BoundedMailbox.Pop failed: msg=%v ok=%v err=%v", msg, ok, err)
	}
}

func TestSandboxProcessTimeoutUsesRustDefaultAndValidation(t *testing.T) {
	client := testClient(t)
	sandbox, err := NewSandbox(client, t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	defer sandbox.Close()

	if _, err := sandbox.ExecuteProcess("true", 0, nil, nil); err != nil {
		t.Fatalf("zero timeout should omit timeout_ms and use Rust default: %v", err)
	}
	if _, err := sandbox.ExecuteProcess("true", -time.Nanosecond, nil, nil); err == nil || !strings.Contains(err.Error(), "timeout_ms") {
		t.Fatalf("negative timeout should reach Rust validation, got %v", err)
	}
}

func TestEventBusFailureDefaultsComeFromRust(t *testing.T) {
	c := testClient(t)
	bus, err := NewEventBus(c, nil, 1)
	if err != nil {
		t.Fatalf("NewEventBus failed: %v", err)
	}
	defer bus.Close()
	pattern := "failure.*"
	if _, err := bus.SubscribeCallback(&pattern, func(EventBusEvent) error {
		return errors.New("subscriber failed")
	}); err != nil {
		t.Fatalf("SubscribeCallback failed: %v", err)
	}
	if _, err := bus.Publish("failure.once", map[string]any{"value": 1}, nil); err != nil {
		t.Fatalf("Publish failed: %v", err)
	}
	failures := bus.DeliveryFailures()
	if len(failures) != 1 || failures[0].ErrorType != "CallbackError" || failures[0].Timestamp <= 0 {
		t.Fatalf("expected Rust-defaulted callback failure, got %#v", failures)
	}
}

func TestSecurityConstructorDefaultsComeFromRust(t *testing.T) {
	c := testClient(t)
	permissions, err := NewPermissionsManager(c, nil, "")
	if err != nil {
		t.Fatalf("NewPermissionsManager default failed: %v", err)
	}
	defer permissions.Close()
	if allowed, err := permissions.Check("read", "any/path"); err != nil || !allowed {
		t.Fatalf("expected Rust default permission mode allow, allowed=%v err=%v", allowed, err)
	}

	masker, err := NewSecretMasker(c, nil, "", "", 0)
	if err != nil {
		t.Fatalf("NewSecretMasker default failed: %v", err)
	}
	defer masker.Close()
	info, err := masker.Info()
	if err != nil {
		t.Fatalf("SecretMasker.Info failed: %v", err)
	}
	if ttl := toFloat64(info["default_ttl_secs"]); ttl != 3600 {
		t.Fatalf("expected Rust default TTL 3600, got %v", ttl)
	}
}

func TestOTelInterceptorUsesRustConfigurationDefaults(t *testing.T) {
	client := testClient(t)
	interceptor, err := NewOTelInterceptor(client, OTelInterceptorOptions{
		ExportToMemory: true,
	}, false, "", "", "")
	if err != nil {
		t.Fatalf("NewOTelInterceptor default failed: %v", err)
	}
	defer interceptor.Close()
	_, _, err = interceptor.OnLifecycle(map[string]any{
		"event": "after_model",
		"context": map[string]any{
			"trace_id":    "0123456789abcdef0123456789abcdef",
			"span_id":     "0123456789abcdef",
			"entity_type": "model",
			"entity_name": "model-defaults",
		},
	})
	if err != nil {
		t.Fatalf("OnLifecycle failed: %v", err)
	}
	spans, err := interceptor.ExportedSpans()
	if err != nil {
		t.Fatalf("ExportedSpans failed: %v", err)
	}
	if len(spans) != 1 {
		t.Fatalf("expected one exported span, got %d", len(spans))
	}
	attrs, _ := spans[0]["attributes"].([]any)
	service := ""
	for _, raw := range attrs {
		attribute, _ := raw.(map[string]any)
		if attribute["key"] == "service.name" {
			value, _ := attribute["value"].(map[string]any)
			service = asString(value["stringValue"])
		}
	}
	if service != "ish-agent" {
		t.Fatalf("expected Rust service-name default, got %q", service)
	}
}

func TestOTelInterceptorPropagatesRustErrors(t *testing.T) {
	client := testClient(t)
	interceptor, err := NewOTelInterceptor(client, OTelInterceptorOptions{ExportToMemory: true}, false, "", "", "")
	if err != nil {
		t.Fatalf("NewOTelInterceptor failed: %v", err)
	}
	if err := interceptor.Close(); err != nil {
		t.Fatalf("Close failed: %v", err)
	}
	if _, err := interceptor.ExportedSpans(); err == nil {
		t.Fatal("ExportedSpans must propagate a closed Rust handle error")
	}
	if _, _, err := interceptor.OnLifecycle(map[string]any{"event": "after_model"}); err == nil {
		t.Fatal("OnLifecycle must propagate a closed Rust handle error")
	}
}

func TestApprovalResumeUsesRustHistoryAndSettlementOperations(t *testing.T) {
	c := testClient(t)
	store, err := NewPersistenceStore(c, ":memory:", "Memory", nil, "")
	if err != nil {
		t.Fatalf("NewPersistenceStore failed: %v", err)
	}
	defer store.Close()
	support, err := NewApprovalResumeSupport(c, store.Handle)
	if err != nil {
		t.Fatalf("NewApprovalResumeSupport failed: %v", err)
	}
	mapValue := func(value any) map[string]any {
		row, _ := value.(map[string]any)
		return row
	}

	root := t.TempDir()
	if err := os.WriteFile(filepath.Join(root, "source.txt"), []byte("current"), 0o600); err != nil {
		t.Fatal(err)
	}
	const completedID = "snap_go_resume_rust_history"
	if err := store.SaveSnapshot(completedID, map[string]any{
		"snapshot_id": completedID, "trace_id": "tr_go_resume", "status": "pending_approval",
		"step_index": 4, "history_json": `[{"role":"assistant","content":"Continue"}]`,
		"pending_actions_json": `[{"id":"call-1","name":"write","arguments":{"path":"source.txt"}}]`,
		"environment_json":     `{"file_hashes":{"source.txt":"old-hash"}}`,
	}, nil); err != nil {
		t.Fatalf("SaveSnapshot failed: %v", err)
	}
	var continuedHistory []any
	result, err := support.Resume(
		context.Background(), completedID,
		func(_ context.Context, rc ApprovalResumeContext) (any, error) {
			continuedHistory = rc.History
			return "continued", nil
		},
		func(map[string]any) (string, error) { return "written", nil },
		nil, true, "", true, "", root,
	)
	if err != nil || result != "continued" {
		t.Fatalf("Resume failed: result=%v err=%v", result, err)
	}
	if len(continuedHistory) != 3 || asString(mapValue(continuedHistory[1])["role"]) != "user" ||
		!strings.Contains(asString(mapValue(continuedHistory[1])["content"]), "files modified") ||
		asString(mapValue(continuedHistory[2])["role"]) != "tool" ||
		asString(mapValue(continuedHistory[2])["tool_call_id"]) != "call-1" ||
		asString(mapValue(continuedHistory[2])["content"]) != "written" {
		t.Fatalf("Rust did not produce canonical warning/action history: %#v", continuedHistory)
	}
	intent, found, err := store.GetIntentByIdempotencyKey("approval:" + completedID + ":call-1")
	if err != nil || !found {
		t.Fatalf("expected resumed side-effect intent, intent=%v found=%v err=%v", intent, found, err)
	}
	if got := intent["arguments_json"]; got != `{"path":"source.txt"}` {
		t.Fatalf("resume intent stored non-canonical tool arguments: got %v", got)
	}
	claim, exists, err := store.GetResumeClaim(completedID)
	if err != nil || !exists || asString(claim["status"]) != "completed" {
		t.Fatalf("expected completed resume claim, claim=%v err=%v", claim, err)
	}

	const failedID = "snap_go_resume_failed"
	if err := store.SaveSnapshot(failedID, map[string]any{
		"snapshot_id": failedID, "trace_id": "tr_go_resume_failed", "status": "pending_approval",
		"step_index": 0, "history_json": "[]",
		"pending_actions_json": `[{"id":"call-fail","name":"write","arguments":{}}]`,
	}, nil); err != nil {
		t.Fatal(err)
	}
	expectedFailure := errors.New("continuation failed")
	_, err = support.Resume(context.Background(), failedID,
		func(context.Context, ApprovalResumeContext) (any, error) { return nil, expectedFailure },
		nil, nil, false, "", false, "warn", ".")
	if !errors.Is(err, expectedFailure) {
		t.Fatalf("expected original continuation failure, got %v", err)
	}
	claim, exists, err = store.GetResumeClaim(failedID)
	if err != nil || !exists || asString(claim["status"]) != "uncertain" {
		t.Fatalf("expected Rust failed settlement to mark claim uncertain, claim=%v err=%v", claim, err)
	}

	const reapprovalID = "snap_go_reapproval"
	const nextID = "snap_go_reapproval_next"
	if err := store.SaveSnapshot(reapprovalID, map[string]any{
		"snapshot_id": reapprovalID, "trace_id": "tr_go_reapproval", "status": "pending_approval",
		"step_index": 1, "history_json": "[]",
		"pending_actions_json": `[{"id":"call-reapproval","name":"write","arguments":{}}]`,
	}, nil); err != nil {
		t.Fatal(err)
	}
	reapproval := &ApprovalRequiredError{
		Reason: "confirm next action", SnapshotID: nextID,
		Action:     map[string]any{"id": "call-next", "name": "write", "arguments": map[string]any{"path": "next.txt"}},
		History:    []map[string]any{{"role": "assistant", "content": "Next"}},
		SourceData: map[string]any{"current": true}, InheritedSourceData: map[string]any{"parent": true},
	}
	_, err = support.Resume(context.Background(), reapprovalID,
		func(context.Context, ApprovalResumeContext) (any, error) { return nil, reapproval },
		nil, nil, true, "", false, "warn", ".")
	var gotReapproval *ApprovalRequiredError
	if !errors.As(err, &gotReapproval) || gotReapproval != reapproval {
		t.Fatalf("expected original approval-required error, got %v", err)
	}
	claim, exists, err = store.GetResumeClaim(reapprovalID)
	if err != nil || !exists || asString(claim["status"]) != "completed" {
		t.Fatalf("expected Rust reapproval settlement to finish prior claim, claim=%v err=%v", claim, err)
	}
	next, err := store.GetSnapshot(nextID)
	if err != nil || next == nil || asString(next.Payload["status"]) != "pending_approval" {
		t.Fatalf("expected Rust reapproval settlement to persist next snapshot, snapshot=%v err=%v", next, err)
	}
}

type stubHTTPAdapter struct{}

func (stubHTTPAdapter) Run(ctx context.Context, prompt string) (any, error) {
	return map[string]any{"content": "http-ok:" + prompt}, nil
}

type approvalHTTPAdapter struct{}

func (approvalHTTPAdapter) Run(context.Context, string) (any, error) {
	return nil, &ApprovalRequiredError{SnapshotID: "a/b", Reason: "confirm"}
}

func TestAgentHttpServerUsesRustApprovalURLDefault(t *testing.T) {
	client := testClient(t)
	server, err := NewAgentHttpServer(client, approvalHTTPAdapter{}, "127.0.0.1", 0, nil, 1<<20, 5*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer server.listener.Close()

	for _, test := range []struct{ base, want string }{
		{"", "/v1/approvals/a%2Fb"},
		{"https://example.test/agent///", "https://example.test/agent/v1/approvals/a%2Fb"},
	} {
		server.SetApprovalWebhook("", test.base, 0)
		req := httptest.NewRequest(http.MethodPost, "/run", strings.NewReader(`{"prompt":"approve"}`))
		resp := httptest.NewRecorder()
		server.serveHTTP(resp, req)
		var body map[string]any
		err := json.Unmarshal(resp.Body.Bytes(), &body)
		if resp.Code != http.StatusAccepted || err != nil || body["resume_url"] != test.want {
			t.Errorf("base %q: status %d, body %s, decode error %v", test.base, resp.Code, resp.Body, err)
		}
	}
}

func (stubHTTPAdapter) Stream(ctx context.Context, prompt string, onEvent StreamEventHandler) (map[string]any, error) {
	onEvent(map[string]any{"event_type": "done", "data": map[string]any{"content": "http-stream:" + prompt}})
	return map[string]any{"content": "http-stream:" + prompt}, nil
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

	srv, err := NewAgentHttpServer(c, stubHTTPAdapter{}, "127.0.0.1", 0, nil, 1<<20, 5*time.Second)
	if err != nil {
		t.Fatalf("NewAgentHttpServer failed: %v", err)
	}
	srv.Start()
	defer srv.Close()

	resp, err := http.Post("http://"+srv.Addr()+"/run", "application/json", bytes.NewBufferString(`{"prompt":"ping"}`))
	if err != nil {
		t.Fatalf("POST /run failed: %v", err)
	}
	body, _ := io.ReadAll(resp.Body)
	_ = resp.Body.Close()
	if resp.StatusCode != 200 || !strings.Contains(string(body), "http-ok:ping") {
		t.Fatalf("unexpected HTTP server response status=%d body=%s", resp.StatusCode, string(body))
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
	agent := NewAgent(c, AgentRunRequest{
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
	})
	res, err := agent.Run(context.Background(), "Compute 21*2")
	if err != nil || res["content"] != "42" || toInt64(res["tool_calls_count"]) != 1 {
		t.Fatalf("Agent.Run with host model callback failed: res=%+v err=%v", res, err)
	}
}

func TestAgentEvaluatorUsesRustRunLifecycleAndReleasesCancelledClaims(t *testing.T) {
	c := testClient(t)
	evaluation := NewEvaluationClient(c)
	callback := func(_ context.Context, input string) (map[string]any, error) {
		if input == "bad" {
			return nil, errors.New("fixture failed")
		}
		return map[string]any{"content": "answer 42", "history": []any{}}, nil
	}
	evaluator, err := NewAgentEvaluator(evaluation, callback)
	if err != nil {
		t.Fatal(err)
	}
	cases := []EvalCase{
		{ID: "good", Input: "good", ExpectedOutputContains: "42"},
		{ID: "bad", Input: "bad", ExpectedOutputContains: "42"},
	}
	result, err := evaluator.RunCases(context.Background(), cases, 2, true, false, "", "")
	if err != nil {
		t.Fatalf("RunCases failed: %v", err)
	}
	if toInt64(result["total"]) != 2 || toInt64(result["passed"]) != 1 || result["artifact"] == nil {
		t.Fatalf("unexpected Rust-finalized evaluation result: %+v", result)
	}

	store, err := NewPersistenceStore(c, ":memory:", "Memory", nil, "")
	if err != nil {
		t.Fatalf("NewPersistenceStore failed: %v", err)
	}
	defer store.Close()
	cancelled, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := evaluator.RunCases(cancelled, cases[:1], 1, false, true, store.Handle, "retry-after-cancel"); err == nil {
		t.Fatal("expected cancelled evaluation to return an error")
	}
	if _, err := evaluator.RunCases(context.Background(), cases[:1], 1, false, true, store.Handle, "retry-after-cancel"); err != nil {
		t.Fatalf("cancelled run claim was not released: %v", err)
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

func TestAgentHttpServerChunkedBodyOverflowReturns413(t *testing.T) {
	client := testClient(t)
	server, err := NewAgentHttpServer(client, stubHTTPAdapter{}, "127.0.0.1", 0, nil, 8, 5*time.Second)
	if err != nil {
		t.Fatalf("NewAgentHttpServer failed: %v", err)
	}
	defer server.Close()

	request := httptest.NewRequest(http.MethodPost, "http://example.test/run", strings.NewReader(`{"prompt":"over limit"}`))
	request.TransferEncoding = []string{"chunked"}
	request.ContentLength = -1
	recorder := httptest.NewRecorder()
	server.serveHTTP(recorder, request)

	if recorder.Code != http.StatusRequestEntityTooLarge {
		t.Fatalf("expected chunked overflow status 413, got %d body=%s", recorder.Code, recorder.Body.String())
	}
	if !strings.Contains(recorder.Body.String(), "Request body too large") {
		t.Fatalf("expected request-too-large response body, got %s", recorder.Body.String())
	}
}
