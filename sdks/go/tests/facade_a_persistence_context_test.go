package tests

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func facAp[T any](v T) *T { return &v }

func facAPersistence(t *testing.T, c *ish.Client, path string) *ish.PersistenceStore {
	t.Helper()
	p, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{
		Path: facAp(path), Mode: facAp(ish.PersistenceCreateRequestModeDiskSync),
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = p.Close() })
	return p
}

func facASampleIntent(id, key string) ish.PersistenceIntentSaveRequestIntent {
	return ish.PersistenceIntentSaveRequestIntent{
		IntentId: id, StepId: "step-1", IdempotencyKey: key, ToolName: "charge",
		ArgumentsJson:  `{"amount":10}`,
		CapabilityTier: ptr(ish.PersistenceIntentSaveRequestIntentCapabilityTierStableIdempotency),
		Status:         ptr(ish.PersistenceIntentSaveRequestIntentStatusPendingIntent),
		CreatedAt:      ptr(1.0), UpdatedAt: ptr(1.0),
	}
}

// TestContextDocumentBM25AndScratchpad (ContextStore part) + TestCoverageContextStoreListClearDocumentsAndStoragePath.
func TestFacadeAContextSetGetDocumentsListClear(t *testing.T) {
	c := open(t)
	store, err := ish.NewContextStore(c, ish.ContextCreateRequest{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()

	rev, err := store.Set(ish.ContextSetRequest{Key: "note", Value: "# Guide\n\nQuartz ledger cipher.\n"})
	if err != nil || rev != 1 {
		t.Fatalf("Set rev=%d err=%v", rev, err)
	}
	entry, err := store.Get(ish.ContextGetRequest{Key: "note"})
	if err != nil || entry == nil || entry.Author != "system" {
		t.Fatalf("Rust did not apply the default context author: entry=%+v err=%v", entry, err)
	}
	if ok, err := store.Has(ish.ContextHasRequest{Key: "note"}); err != nil || !ok {
		t.Fatalf("Has: ok=%v err=%v", ok, err)
	}
	if missing, err := store.Get(ish.ContextGetRequest{Key: "absent"}); err != nil || missing != nil {
		t.Fatalf("missing key: %+v err=%v", missing, err)
	}
	out, err := store.SearchDocument(ish.ContextDocumentSearchRequest{Key: "note", Query: "quartz", Limit: facAp(int64(3))})
	if err != nil || !strings.Contains(strings.ToLower(out), "quartz") {
		t.Fatalf("SearchDocument out=%q err=%v", out, err)
	}

	if _, err := store.Set(ish.ContextSetRequest{Key: "guide", Value: "# Guide\n\nQuartz ledger cipher.\n\n## Usage\n\nRun it.\n"}); err != nil {
		t.Fatal(err)
	}
	if _, err := store.Set(ish.ContextSetRequest{Key: "other", Value: "plain text"}); err != nil {
		t.Fatal(err)
	}
	entries, err := store.List()
	if err != nil || len(entries) != 3 {
		t.Fatalf("entries=%#v err=%v", entries, err)
	}
	overview, err := store.InspectDocument(ish.ContextDocumentInspectRequest{Key: "guide"})
	if err != nil || !strings.Contains(overview, "Guide") {
		t.Fatalf("overview=%q err=%v", overview, err)
	}
	stats, err := store.DocumentStats(ish.ContextDocumentStatsRequest{Key: "guide"})
	if err != nil || stats.Format != "markdown" || stats.InspectCalls != 1 {
		t.Fatalf("stats=%#v err=%v", stats, err)
	}
	if err := store.Clear(); err != nil {
		t.Fatal(err)
	}
	entries, err = store.List()
	if err != nil || len(entries) != 0 {
		t.Fatalf("entries after clear=%#v err=%v", entries, err)
	}
	if ok, err := store.Has(ish.ContextHasRequest{Key: "guide"}); err != nil || ok {
		t.Fatalf("has after clear=%v err=%v", ok, err)
	}
}

// TestContextDeleteForwardsAllOptionalRevisionValuesToRust: the typed request has a single
// *int64 ExpectedRev, so the "multiple revisions" scalar-validation case is not expressible;
// the delete semantics Rust owns are asserted instead.
func TestFacadeAContextDeleteExpectedRevision(t *testing.T) {
	c := open(t)
	store, err := ish.NewContextStore(c, ish.ContextCreateRequest{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	if _, err := store.Set(ish.ContextSetRequest{Key: "entry", Value: "value"}); err != nil {
		t.Fatal(err)
	}
	if res, err := store.Delete(ish.ContextDeleteRequest{Key: "entry", ExpectedRev: facAp(int64(2))}); err == nil {
		t.Logf("stale expected_rev result: %+v", res)
		if res.Deleted {
			t.Fatalf("stale expected_rev must not delete: %+v", res)
		}
	}
	if ok, _ := store.Has(ish.ContextHasRequest{Key: "entry"}); !ok {
		t.Fatal("entry must survive a stale-revision delete")
	}
	res, err := store.Delete(ish.ContextDeleteRequest{Key: "entry", ExpectedRev: facAp(int64(1))})
	if err != nil || !res.Deleted {
		t.Fatalf("delete with matching revision: %+v err=%v", res, err)
	}
}

// TestMutationContextPromptAndFileWriteReturnRustValues plus the storage-path part of the coverage test.
// Prompt is a facade method; context.write_file / context.check_storage_path are not facade methods
// (they carry storage_dir, not a handle) and are exercised through the typed client operations.
func TestFacadeAContextPromptAndFileOperations(t *testing.T) {
	c := open(t)
	dir := t.TempDir()
	store, err := ish.NewContextStore(c, ish.ContextCreateRequest{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	if _, err := store.Set(ish.ContextSetRequest{Key: "alpha-key", Value: "alpha body text"}); err != nil {
		t.Fatal(err)
	}
	prompt, err := store.Prompt(ish.ContextPromptRequest{StorageDir: &dir})
	if err != nil || !strings.Contains(prompt, "alpha-key") || strings.Contains(prompt, "~MUTATED") {
		t.Fatalf("prompt=%q err=%v", prompt, err)
	}

	resolved, _ := filepath.EvalSymlinks(dir)
	w, err := c.ContextFileWrite(ish.ContextFileWriteRequest{StorageDir: &dir, Filename: "out.txt", Content: "payload"})
	if err != nil || filepath.Base(w.Path) != "out.txt" || !sameDir(filepath.Dir(w.Path), resolved) {
		t.Fatalf("write=%#v err=%v", w, err)
	}
	raw, err := os.ReadFile(w.Path)
	if err != nil || string(raw) != "payload" {
		t.Fatalf("file=%q err=%v", raw, err)
	}
	p, err := c.ContextCheckStoragePath(ish.ContextCheckStoragePathRequest{StorageDir: &dir, Filename: "report.txt"})
	if err != nil || filepath.Base(p.Path) != "report.txt" {
		t.Fatalf("path=%#v err=%v", p, err)
	}
	if _, err := c.ContextCheckStoragePath(ish.ContextCheckStoragePathRequest{StorageDir: &dir, Filename: "../escape.txt"}); err == nil {
		t.Fatal("Rust must reject a path escaping storage_dir")
	}
}

// TestFacadeAContextStorageDirBoundToHandle covers context.create {storage_dir}: the storage-backed
// operations resolve the directory from the handle when the request carries none.
func TestFacadeAContextStorageDirBoundToHandle(t *testing.T) {
	c := open(t)
	dir := t.TempDir()
	store, err := ish.NewContextStore(c, ish.ContextCreateRequest{StorageDir: &dir}, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	w, err := store.WriteFile(ish.ContextFileWriteRequest{Filename: "bound.txt", Content: "from handle"})
	resolved, _ := filepath.EvalSymlinks(dir)
	if err != nil || filepath.Base(w.Path) != "bound.txt" || !sameDir(filepath.Dir(w.Path), resolved) {
		t.Fatalf("write=%#v err=%v", w, err)
	}
	content, err := store.ReadFile(ish.ContextFileReadRequest{Filename: "bound.txt"})
	if err != nil || content != "from handle" {
		t.Fatalf("content=%q err=%v", content, err)
	}
	if _, err := store.CheckStoragePath(ish.ContextCheckStoragePathRequest{Filename: "../escape.txt"}); err == nil {
		t.Fatal("Rust must reject a path escaping the handle's storage_dir")
	}
	tools, err := store.AgentTools(ish.ContextAgentToolsRequest{})
	if err != nil {
		t.Fatal(err)
	}
	found := false
	for _, tool := range tools {
		found = found || tool["name"] == "write_artifact"
	}
	if !found {
		t.Fatalf("a handle with a storage_dir offers the artifact tools: %v", tools)
	}
	unbound, err := ish.NewContextStore(c, ish.ContextCreateRequest{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer unbound.Close()
	if _, err := unbound.WriteFile(ish.ContextFileWriteRequest{Filename: "x.txt", Content: "y"}); err == nil {
		t.Fatal("a handle without a storage_dir has no directory to write to")
	}
}

// TestPersistentContextAndMemoryStoresSurvivePersistenceReopen +
// TestPersistentStateConstructorsRequirePersistenceAndNamespace.
func TestFacadeAPersistentContextAndMemorySurviveReopen(t *testing.T) {
	c := open(t)
	db := filepath.Join(t.TempDir(), "state.sqlite")
	persistence, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{Path: &db, Mode: facAp(ish.PersistenceCreateRequestModeDiskSync)})
	if err != nil {
		t.Fatal(err)
	}
	ctxStore, err := ish.NewContextStore(c, ish.ContextCreateRequest{Namespace: facAp("ctx-test")}, persistence)
	if err != nil {
		t.Fatal(err)
	}
	memStore, err := ish.NewMemoryStore(c, ish.MemoryCreateRequest{DefaultScope: facAp("team"), Namespace: facAp("mem-test")}, persistence)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := ctxStore.Set(ish.ContextSetRequest{Key: "release", Value: map[string]any{"version": "0.1.0"}}); err != nil {
		t.Fatal(err)
	}
	if err := memStore.Store(ish.MemoryStoreRequest{Key: "deployment", Content: "staging uses region east", Scope: facAp("ops")}); err != nil {
		t.Fatal(err)
	}
	for _, closer := range []func() error{ctxStore.Close, memStore.Close, persistence.Close} {
		if err := closer(); err != nil {
			t.Fatal(err)
		}
	}

	persistence, err = ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{Path: &db, Mode: facAp(ish.PersistenceCreateRequestModeDiskSync)})
	if err != nil {
		t.Fatal(err)
	}
	defer persistence.Close()
	ctxStore, err = ish.NewContextStore(c, ish.ContextCreateRequest{Namespace: facAp("ctx-test")}, persistence)
	if err != nil {
		t.Fatal(err)
	}
	defer ctxStore.Close()
	memStore, err = ish.NewMemoryStore(c, ish.MemoryCreateRequest{DefaultScope: facAp("team"), Namespace: facAp("mem-test")}, persistence)
	if err != nil {
		t.Fatal(err)
	}
	defer memStore.Close()
	entry, err := ctxStore.Get(ish.ContextGetRequest{Key: "release"})
	if err != nil || entry == nil {
		t.Fatalf("persisted context entry: %+v err=%v", entry, err)
	}
	if v, ok := entry.Value.(map[string]any); !ok || v["version"] != "0.1.0" {
		t.Fatalf("persisted context entry mismatch: %+v", entry)
	}
	value, err := memStore.Get(ish.MemoryGetRequest{Key: "deployment", Scope: facAp("ops")})
	if err != nil || value == nil || *value != "staging uses region east" {
		t.Fatalf("persisted memory entry mismatch: value=%v err=%v", value, err)
	}
}

func TestFacadeAPersistentStateConstructorsRequirePersistenceAndNamespace(t *testing.T) {
	c := open(t)
	if _, err := ish.NewContextStore(c, ish.ContextCreateRequest{Namespace: facAp("ctx")}, nil); err == nil || !strings.Contains(err.Error(), "provided together") {
		t.Fatalf("expected missing persistence error, got %v", err)
	}
	persistence := facAPersistence(t, c, filepath.Join(t.TempDir(), "namespace.sqlite"))
	if _, err := ish.NewMemoryStore(c, ish.MemoryCreateRequest{DefaultScope: facAp("team"), Namespace: facAp("  ")}, persistence); err == nil || !strings.Contains(err.Error(), "namespace") {
		t.Fatalf("expected empty namespace error, got %v", err)
	}
}

// TestPersistenceAndRunnerCheckpointRustOperations (PersistenceStore part) +
// TestCoveragePersistenceDurableAckAndIntentLookup.
func TestFacadeAPersistenceIntentsAndDurableAck(t *testing.T) {
	c := open(t)
	store := facAPersistence(t, c, filepath.Join(t.TempDir(), "p.sqlite"))

	claim, err := store.ClaimIrreversibleIntent(ish.PersistenceIntentClaimIrreversibleRequest{Intent: ish.PersistenceIntentClaimIrreversibleRequestIntent{
		IntentId: "intent", StepId: "step", IdempotencyKey: "idem", ToolName: "charge",
		ArgumentsJson:  `{"amount":10}`,
		CapabilityTier: ish.PersistenceIntentClaimIrreversibleRequestIntentCapabilityTierNeither,
		Status:         "PendingIntent", CreatedAt: 1, UpdatedAt: 1,
	}})
	if err != nil || !claim.Claimed {
		t.Fatalf("ClaimIrreversibleIntent: %+v err=%v", claim, err)
	}

	seq, err := store.SaveIntent(ish.PersistenceIntentSaveRequest{Intent: facASampleIntent("intent-1", "idem-1")})
	if err != nil {
		t.Fatal(err)
	}
	ack, err := store.AwaitDurableAck(ish.PersistenceAwaitDurableAckRequest{Seq: seq, TimeoutMs: facAp(5000.0)})
	if err != nil || !ack.Acknowledged || ack.Seq != seq {
		t.Fatalf("AwaitDurableAck: %+v err=%v", ack, err)
	}
	found, err := store.GetIntentByIdempotencyKey(ish.PersistenceIntentGetByKeyRequest{IdempotencyKey: facAp("idem-1")})
	if err != nil || found == nil || found.IntentId != "intent-1" || found.ToolName != "charge" {
		t.Fatalf("lookup: %+v err=%v", found, err)
	}
	if none, err := store.GetIntentByIdempotencyKey(ish.PersistenceIntentGetByKeyRequest{IdempotencyKey: facAp("missing")}); err != nil || none != nil {
		t.Fatalf("missing key: %+v err=%v", none, err)
	}
}

// TestMutationPersistenceIntentUpdateReturnsSequence + the GetIntent check from
// TestTransactionalSideEffect... (status transitions persisted by Rust).
func TestFacadeAPersistenceIntentUpdateReturnsSequence(t *testing.T) {
	c := open(t)
	store := facAPersistence(t, c, filepath.Join(t.TempDir(), "m.sqlite"))
	saved, err := store.SaveIntent(ish.PersistenceIntentSaveRequest{Intent: facASampleIntent("i-m", "k-m")})
	if err != nil {
		t.Fatal(err)
	}
	updated, err := store.UpdateIntentStatus(ish.PersistenceIntentUpdateRequest{
		IntentId: facAp("i-m"), Status: facAp(ish.PersistenceIntentUpdateRequestStatusCommittedIntent),
	})
	if err != nil || updated != saved+1 {
		t.Fatalf("saved=%d updated=%d err=%v", saved, updated, err)
	}
	intent, err := store.GetIntent(ish.PersistenceIntentGetRequest{IntentId: facAp("i-m")})
	if err != nil || intent == nil || intent.Status != ish.PersistenceIntentGetResponseIntentStatusCommittedIntent {
		t.Fatalf("intent=%+v err=%v", intent, err)
	}
	if _, err := store.UpdateIntentStatus(ish.PersistenceIntentUpdateRequest{
		IntentId: facAp("i-m"), Status: facAp(ish.PersistenceIntentUpdateRequestStatusManualReconciliationRequired),
	}); err != nil {
		t.Fatal(err)
	}
	intent, err = store.GetIntent(ish.PersistenceIntentGetRequest{IntentId: facAp("i-m")})
	if err != nil || intent == nil || intent.Status != ish.PersistenceIntentGetResponseIntentStatusManualReconciliationRequired {
		t.Fatalf("intent=%+v err=%v", intent, err)
	}
}

func TestFacadeAPersistenceTracesSpansMessagesAndSteps(t *testing.T) {
	c := open(t)
	store := facAPersistence(t, c, filepath.Join(t.TempDir(), "m.sqlite"))
	if err := store.StartTrace(ish.PersistenceTraceStartRequest{TraceId: facAp("tr1"), AgentName: facAp("agent-a"), InputPrompt: facAp("do it"), StartTime: facAp(100.0)}); err != nil {
		t.Fatal(err)
	}
	if err := store.LogSpan(ish.PersistenceSpanLogRequest{
		SpanId: "sp1", TraceId: "tr1", Name: "span-name", EntityType: facAp("tool"),
		Output: map[string]any{"v": 1}, DurationMs: facAp(3.0),
	}); err != nil {
		t.Fatal(err)
	}
	if err := store.FinishTrace(ish.PersistenceTraceFinishRequest{TraceId: facAp("tr1"), Status: facAp("completed"), EndTime: facAp(105.0)}); err != nil {
		t.Fatal(err)
	}
	traces, err := store.ListTraces(ish.PersistenceTraceListRequest{})
	if err != nil || len(traces) != 1 || traces[0].TraceId != "tr1" || traces[0].Status != "completed" || traces[0].AgentName != "agent-a" {
		t.Fatalf("traces=%#v err=%v", traces, err)
	}
	spans, err := store.ListSpans(ish.PersistenceSpanListRequest{TraceId: "tr1"})
	if err != nil || len(spans) != 1 || spans[0].SpanId != "sp1" || spans[0].Name != "span-name" {
		t.Fatalf("spans=%#v err=%v", spans, err)
	}
	if err := store.SaveSessionMessage(ish.PersistenceSessionSaveMessageRequest{SessionId: facAp("sess"), Role: facAp("user"), Content: facAp("hello"), CreatedAt: facAp(1.0)}); err != nil {
		t.Fatal(err)
	}
	msgs, err := store.GetSessionMessages(ish.PersistenceSessionGetMessagesRequest{SessionId: facAp("sess")})
	if err != nil || len(msgs) != 1 || msgs[0].Role != "user" || msgs[0].Content == nil || *msgs[0].Content != "hello" {
		t.Fatalf("msgs=%#v err=%v", msgs, err)
	}
	snapID, err := store.SaveStep(ish.PersistenceStepSaveRequest{
		WorkflowId: facAp("wf-m"), StepName: facAp("step-a"), StepKey: facAp("key-a"), Status: facAp("completed"),
		Input: map[string]any{"i": 1}, Output: map[string]any{"o": 2}, DurationMs: facAp(4.0),
	})
	if err != nil || snapID == "" || snapID == "~MUTATED" {
		t.Fatalf("snapshot id=%q err=%v", snapID, err)
	}
	step, err := store.GetStep(ish.PersistenceStepGetRequest{SnapshotId: &snapID})
	if err != nil || step == nil || step.StepName != "step-a" {
		t.Fatalf("step=%#v err=%v", step, err)
	}
	workflows, err := store.ListWorkflows(ish.PersistenceWorkflowListRequest{})
	if err != nil || len(workflows) != 1 || workflows[0].WorkflowId != "wf-m" {
		t.Fatalf("workflows=%#v err=%v", workflows, err)
	}
}

// TestListWorkflowsLeavesOmittedLimitToRust: Go-side request-building assertion becomes "limit unset
// still returns Rust's default result; explicit zero limit reaches Rust".
func TestFacadeAListWorkflowsOmittedAndExplicitLimit(t *testing.T) {
	c := open(t)
	store := facAPersistence(t, c, filepath.Join(t.TempDir(), "wf.sqlite"))
	for _, wf := range []string{"wf-1", "wf-2"} {
		if _, err := store.SaveStep(ish.PersistenceStepSaveRequest{WorkflowId: facAp(wf), StepName: facAp("s"), Status: facAp("completed")}); err != nil {
			t.Fatal(err)
		}
	}
	all, err := store.ListWorkflows(ish.PersistenceWorkflowListRequest{})
	if err != nil || len(all) != 2 {
		t.Fatalf("omitted limit: %#v err=%v", all, err)
	}
	one, err := store.ListWorkflows(ish.PersistenceWorkflowListRequest{Limit: facAp(int64(1))})
	if err != nil || len(one) != 1 {
		t.Fatalf("limit 1: %#v err=%v", one, err)
	}
	zero, err := store.ListWorkflows(ish.PersistenceWorkflowListRequest{Limit: facAp(int64(0))})
	if err != nil || len(zero) != 0 {
		t.Fatalf("explicit limit 0 must reach Rust and return nothing: %#v err=%v", zero, err)
	}
}

// TestMutationPersistenceSnapshotClaimLifecycle + reconcile part of
// TestCoverageApprovalResumeInspectFinishAndReconcile (without ApprovalResumeSupport).
func TestFacadeAPersistenceSnapshotClaimLifecycle(t *testing.T) {
	c := open(t)
	store := facAPersistence(t, c, filepath.Join(t.TempDir(), "m.sqlite"))
	payload := map[string]any{"snapshot_id": "snap-m", "status": "pending_approval", "step_index": 0}
	if err := store.SaveSnapshot(ish.PersistenceSnapshotSaveRequest{SnapshotId: facAp("snap-m"), Payload: payload}); err != nil {
		t.Fatal(err)
	}
	snap, err := store.GetSnapshot(ish.PersistenceSnapshotGetRequest{SnapshotId: "snap-m"})
	if err != nil || snap == nil || snap.Revision == nil || snap.Payload["status"] != "pending_approval" {
		t.Fatalf("snapshot=%#v err=%v", snap, err)
	}
	rev := *snap.Revision
	claimed, err := store.ClaimResume(ish.PersistenceSnapshotClaimResumeRequest{SnapshotId: "snap-m", ExpectedRevision: rev, ClaimToken: "tok"})
	if err != nil || !claimed {
		t.Fatalf("claimed=%v err=%v", claimed, err)
	}
	if again, err := store.ClaimResume(ish.PersistenceSnapshotClaimResumeRequest{SnapshotId: "snap-m", ExpectedRevision: rev, ClaimToken: "tok2"}); err != nil || again {
		t.Fatalf("second claim=%v err=%v", again, err)
	}
	payload["status"] = "running"
	saved, err := store.SaveSnapshotClaimed(ish.PersistenceSnapshotSaveClaimedRequest{SnapshotId: "snap-m", ExpectedRevision: rev, ClaimToken: "tok", Payload: payload})
	if err != nil || !saved.Saved || saved.Revision == nil || *saved.Revision != rev+1 {
		t.Fatalf("saved=%#v err=%v", saved, err)
	}
	stale, err := store.SaveSnapshotClaimed(ish.PersistenceSnapshotSaveClaimedRequest{SnapshotId: "snap-m", ExpectedRevision: rev, ClaimToken: "wrong", Payload: payload})
	if err != nil || stale.Saved {
		t.Fatalf("stale save=%#v err=%v", stale, err)
	}
	if ok, err := store.FinishResume(ish.PersistenceSnapshotFinishResumeRequest{SnapshotId: "snap-m", ClaimToken: "wrong", Status: ish.PersistenceSnapshotFinishResumeRequestStatusCompleted}); err != nil || ok {
		t.Fatalf("finish wrong token=%v err=%v", ok, err)
	}
	if ok, err := store.FinishResume(ish.PersistenceSnapshotFinishResumeRequest{SnapshotId: "snap-m", ClaimToken: "tok", Status: ish.PersistenceSnapshotFinishResumeRequestStatusCompleted}); err != nil || !ok {
		t.Fatalf("finish=%v err=%v", ok, err)
	}
	claim, err := store.GetResumeClaim(ish.PersistenceSnapshotGetResumeClaimRequest{SnapshotId: "snap-m"})
	if err != nil || claim == nil || claim.Status != "completed" {
		t.Fatalf("claim=%#v err=%v", claim, err)
	}
}

func TestFacadeAPersistenceReconcileUncertainResume(t *testing.T) {
	c := open(t)
	store := facAPersistence(t, c, filepath.Join(t.TempDir(), "r.sqlite"))
	snapshot := map[string]any{
		"snapshot_id": "snap_uncertain", "trace_id": "tr_resume", "status": "pending_approval", "step_index": 0,
		"history_json":         "[]",
		"pending_actions_json": `[{"id":"call_1","name":"write","arguments":{}}]`,
	}
	if err := store.SaveSnapshot(ish.PersistenceSnapshotSaveRequest{SnapshotId: facAp("snap_uncertain"), Payload: snapshot}); err != nil {
		t.Fatal(err)
	}
	snap, err := store.GetSnapshot(ish.PersistenceSnapshotGetRequest{SnapshotId: "snap_uncertain"})
	if err != nil || snap == nil || snap.Revision == nil {
		t.Fatalf("snap=%#v err=%v", snap, err)
	}
	if ok, err := store.ClaimResume(ish.PersistenceSnapshotClaimResumeRequest{SnapshotId: "snap_uncertain", ExpectedRevision: *snap.Revision, ClaimToken: "tok"}); err != nil || !ok {
		t.Fatalf("claim=%v err=%v", ok, err)
	}
	if ok, err := store.FinishResume(ish.PersistenceSnapshotFinishResumeRequest{SnapshotId: "snap_uncertain", ClaimToken: "tok", Status: ish.PersistenceSnapshotFinishResumeRequestStatusUncertain}); err != nil || !ok {
		t.Fatalf("finish uncertain=%v err=%v", ok, err)
	}
	req := ish.PersistenceSnapshotReconcileResumeRequest{
		SnapshotId: "snap_uncertain", Resolution: ish.PersistenceSnapshotReconcileResumeRequestResolutionRetry,
		SafeToRetry: facAp(true),
	}
	if ok, err := store.ReconcileResume(req); err != nil || ok {
		t.Fatalf("running process must block reconcile: ok=%v err=%v", ok, err)
	}
	req.ProcessStopped = true
	if ok, err := store.ReconcileResume(req); err != nil || !ok {
		t.Fatalf("reconcile ok=%v err=%v", ok, err)
	}
	claim, err := store.GetResumeClaim(ish.PersistenceSnapshotGetResumeClaimRequest{SnapshotId: "snap_uncertain"})
	if err != nil || claim == nil || claim.Status != "retry_authorized" {
		t.Fatalf("claim after reconcile: %#v err=%v", claim, err)
	}
	if none, err := store.GetResumeClaim(ish.PersistenceSnapshotGetResumeClaimRequest{SnapshotId: "never-claimed"}); err != nil || none != nil {
		t.Fatalf("unclaimed snapshot: %#v err=%v", none, err)
	}
}

// Coverage for GetRingBufferStats/Flush (old wrapper converted to a RingBufferStats struct;
// the facade returns the typed Rust response directly).
func TestFacadeAPersistenceFlushAndRingBufferStats(t *testing.T) {
	c := open(t)
	store := facAPersistence(t, c, filepath.Join(t.TempDir(), "rb.sqlite"))
	if _, err := store.SaveIntent(ish.PersistenceIntentSaveRequest{Intent: facASampleIntent("rb", "rb-key")}); err != nil {
		t.Fatal(err)
	}
	if _, err := store.Flush(); err != nil {
		t.Fatal(err)
	}
	stats, err := store.GetRingBufferStats()
	if err != nil || stats.Capacity <= 0 {
		t.Fatalf("stats=%+v err=%v", stats, err)
	}
}

// sameDir compares a directory Rust canonicalised with one Go resolved. On Windows Rust's canonical form carries the
// verbatim `\\?\` prefix, which names the same directory.
func sameDir(fromRust, fromGo string) bool {
	return strings.TrimPrefix(fromRust, `\\?\`) == strings.TrimPrefix(fromGo, `\\?\`)
}
